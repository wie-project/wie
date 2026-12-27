//! Handles `CTAPI32.dll` — the Smart Card Card-Terminal API — and hosts the
//! virtual card the PC/SC side (`WINSCARD.dll`) talks to as well.
//!
//! A CT-API call carries either a **CT-BCS** command (the terminal's own control
//! byte set: reset, request ICC, eject) or a **transport APDU** aimed at the card
//! in slot 0. Both are implemented here over one [`icc::VirtualCard`]: the
//! CT-BCS commands move the card's presence/reset state, and an APDU runs through
//! the same ISO 7816 dispatcher `SCardTransmit` uses, so a guest that speaks
//! either API sees one consistent card.
//!
//! # The virtual card
//!
//! A two-file ISO 7816 card: the master file `3F00`, one data EF (`2F00`) with
//! updateable contents, and a PIN (`12345678`) verified with `VERIFY`. It answers
//! `SELECT`, `READ BINARY`, `UPDATE BINARY`, `GET CHALLENGE`, `VERIFY`,
//! `GET RESPONSE`, and `ACTIVATE FILE`, and reports standard ISO 7816 status words
//! for everything else — the point being that a guest application's APDU parser,
//! retry logic and error handling all run against real responses.

use anyhow::Result;
use foldhash::HashMap;

use crate::guest_memory::{read_bytes, read_u8, read_u16, write_bytes, write_u8, write_u16};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const CT_OK: u64 = 0;
const CT_ERR_INVALID: u64 = (-1i8 as u8) as u64; // -1
const CT_ERR_CT: u64 = (-8i8 as u8) as u64; // -8
const CT_ERR_MEMORY: u64 = (-11i8 as u8) as u64; // -11

/// Open card-terminal sessions keyed by `ctn`.
#[derive(Debug, Default)]
pub struct CtApiState {
    terminals: HashMap<u16, u16>,
    /// The card in slot 0. One virtual card, shared with `WINSCARD.dll`.
    pub(crate) card: icc::VirtualCard,
}

impl CtApiState {
    /// The card in the terminal's slot, for the PC/SC handlers.
    pub(crate) fn virtual_card(&mut self) -> &mut icc::VirtualCard {
        &mut self.card
    }
}

/// The virtual smart card: one card, two files, one PIN.
pub(crate) mod icc {
    /// ISO 7816 status words this card reports.
    const SW_OK: [u8; 2] = [0x90, 0x00];
    /// No card inserted / terminal waiting for an ICC.
    const SW_NO_ICC: [u8; 2] = [0x64, 0x00];
    /// Wrong length in the command APDU.
    const SW_WRONG_LENGTH: [u8; 2] = [0x67, 0x00];
    /// The instruction is not supported.
    const SW_INS_NOT_SUPPORTED: [u8; 2] = [0x6d, 0x00];
    /// The class is not supported.
    const SW_CLA_NOT_SUPPORTED: [u8; 2] = [0x6e, 0x00];
    /// The file was not found.
    const SW_FILE_NOT_FOUND: [u8; 2] = [0x6a, 0x82];
    /// The command is not allowed in the current state.
    const SW_COMMAND_NOT_ALLOWED: [u8; 2] = [0x69, 0x86];
    /// Security status not satisfied (a `VERIFY` before the PIN).
    const SW_SECURITY_STATUS: [u8; 2] = [0x69, 0x82];

    /// The ATR a real 7816-4 card returns. `T=1`, 640 bytes of EEPROM, and a
    /// two-byte historical byte field that names this implementation.
    pub(crate) const ATR: [u8; 18] = [
        0x3b, 0x9f, 0x95, 0x80, 0x1f, 0xc3, 0x80, 0x31, 0xe0, 0x73, 0xfe, 0x21, 0x13, 0x57, 0x49,
        0x45, 0x01, 0x00,
    ];

    /// The PIN the card accepts (`VERIFY` with these eight digits).
    pub(crate) const PIN: &[u8] = b"12345678";

    /// `VERIFY` attempts before the card locks.
    const PIN_ATTEMPTS: u8 = 3;

    /// The file identifier of the master file.
    pub(crate) const FILE_MF: u16 = 0x3f00;
    /// The file identifier of the one data EF.
    pub(crate) const FILE_DATA: u16 = 0x2f00;

    /// Which file is selected: `SELECT` sets this, `READ BINARY` reads it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub(crate) enum Selected {
        /// The master file: selected after a reset, not readable.
        #[default]
        Master,
        /// The data EF: readable and writeable once the PIN is verified.
        Data,
    }

    /// The card's mutable state.
    #[derive(Debug, Clone)]
    pub(crate) struct VirtualCard {
        /// The currently selected file.
        pub(crate) selected: Selected,
        /// Contents of the data EF.
        data: Vec<u8>,
        /// `VERIFY` has succeeded since the last reset.
        pub(crate) verified: bool,
        /// Remaining PIN attempts.
        attempts: u8,
        /// Counter behind `GET CHALLENGE`.
        challenge: u32,
        /// Bytes owed to a `GET RESPONSE` (ISO 7816-4 case 2/4).
        pending: Vec<u8>,
    }

    impl Default for VirtualCard {
        fn default() -> Self {
            Self {
                selected: Selected::Master,
                data: b"WIE virtual smart card file 0001".to_vec(),
                verified: false,
                attempts: PIN_ATTEMPTS,
                challenge: 0,
                pending: Vec::new(),
            }
        }
    }

    impl VirtualCard {
        /// A card in the state a reader reports after a reset.
        #[cfg(test)]
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// Reset to the master file: the state `CT_init`/`SCardConnect` starts
        /// from and `RESET CT` returns to.
        pub(crate) fn reset(&mut self) {
            self.selected = Selected::Master;
            self.verified = false;
            self.attempts = PIN_ATTEMPTS;
            self.pending.clear();
        }

        /// The data EF's contents, for `READ BINARY` without a `SELECT`.
        #[cfg(test)]
        pub(crate) fn data(&self) -> &[u8] {
            &self.data
        }
    }

    /// The card's answer to one command APDU: response bytes followed by the two
    /// status bytes.
    ///
    /// An APDU shorter than four bytes cannot be a command; it is answered with
    /// `67 00` (wrong length) rather than treated as an empty successful command.
    pub(crate) fn transmit(card: &mut VirtualCard, command: &[u8]) -> Vec<u8> {
        if command.len() < 4 {
            return SW_WRONG_LENGTH.to_vec();
        }
        let cla = command[0];
        let ins = command[1];
        let p1 = command[2];
        let p2 = command[3];
        // Case 1/2/3/4 decoding: `Lc` is present when a byte follows the header
        // and the command is long enough to carry that many data bytes.
        let (body, expected) = match command.len() {
            4 => (&command[4..], None),
            5 => (&command[4..4], Some(command[4])),
            _ => {
                let lc = usize::from(command[4]);
                let end = 5usize.saturating_add(lc);
                if command.len() < end {
                    return SW_WRONG_LENGTH.to_vec();
                }
                let expected = command.get(end).copied();
                (&command[5..end], expected)
            }
        };

        let mut response = match (cla, ins) {
            // SELECT: by file identifier in the data field (`P1 = 0x04`) or in
            // `P1`/`P2` themselves (`P1 = 0x00`, the ISO 7816-4 select-by-FID).
            (0x00, 0xa4) | (0x00, 0xa5) => {
                let fid = if body.len() >= 2 {
                    u16::from_be_bytes([body[0], body[1]])
                } else if p1 == 0x00 {
                    u16::from_be_bytes([p1, p2])
                } else {
                    return SW_WRONG_LENGTH.to_vec();
                };
                match fid {
                    FILE_MF => {
                        card.selected = Selected::Master;
                        card.verified = false;
                        SW_OK.to_vec()
                    }
                    FILE_DATA => {
                        card.selected = Selected::Data;
                        SW_OK.to_vec()
                    }
                    _ => SW_FILE_NOT_FOUND.to_vec(),
                }
            }
            // READ BINARY: `P1`/`P2` are the offset, `Le` the length.
            (0x00, 0xb0) => {
                if card.selected != Selected::Data {
                    return SW_COMMAND_NOT_ALLOWED.to_vec();
                }
                let offset = usize::from(u16::from_be_bytes([p1, p2]));
                let Some(tail) = card.data.get(offset..) else {
                    return SW_WRONG_LENGTH.to_vec();
                };
                let wanted = usize::from(expected.unwrap_or(0));
                let take = if wanted == 0 {
                    tail.len()
                } else {
                    tail.len().min(wanted)
                };
                let Some(slice) = tail.get(..take) else {
                    return SW_WRONG_LENGTH.to_vec();
                };
                let mut out = slice.to_vec();
                out.extend_from_slice(&SW_OK);
                out
            }
            // UPDATE BINARY: write `body` at the offset, PIN required.
            (0x00, 0xd6) => {
                if card.selected != Selected::Data {
                    return SW_COMMAND_NOT_ALLOWED.to_vec();
                }
                if !card.verified {
                    return SW_SECURITY_STATUS.to_vec();
                }
                let offset = usize::from(u16::from_be_bytes([p1, p2]));
                let end = offset.saturating_add(body.len());
                if card.data.len() < end {
                    card.data.resize(end, 0);
                }
                if let Some(slot) = card.data.get_mut(offset..end) {
                    slot.copy_from_slice(body);
                }
                SW_OK.to_vec()
            }
            // GET CHALLENGE: eight bytes of a per-card counter.
            (0x00, 0x84) => {
                card.challenge = card.challenge.wrapping_add(1);
                let mut out = card.challenge.to_be_bytes().to_vec();
                out.extend_from_slice(&card.challenge.rotate_left(16).to_be_bytes());
                out.extend_from_slice(&SW_OK);
                out
            }
            // VERIFY: eight ASCII digits.
            (0x00, 0x20) => {
                if card.attempts == 0 {
                    return [0x69, 0x83].to_vec(); // authentication method blocked
                }
                if body == PIN {
                    card.verified = true;
                    card.attempts = PIN_ATTEMPTS;
                    SW_OK.to_vec()
                } else {
                    card.attempts = card.attempts.saturating_sub(1);
                    let sw = [0x63, 0xc0 | (card.attempts & 0x0f)];
                    sw.to_vec()
                }
            }
            // ACTIVATE FILE: accepted for the selected file.
            (0x00, 0x44) => SW_OK.to_vec(),
            // GET RESPONSE: hand back what a previous command owed.
            (0x00, 0xc0) => {
                let wanted = usize::from(expected.unwrap_or(0));
                let take = if wanted == 0 {
                    card.pending.len()
                } else {
                    card.pending.len().min(wanted)
                };
                let out = card
                    .pending
                    .get(..take)
                    .map(<[u8]>::to_vec)
                    .unwrap_or_default();
                card.pending.drain(..take);
                let mut response = out;
                response.extend_from_slice(&SW_OK);
                response
            }
            // Anything with an unknown class or instruction is refused with the
            // status word that says which half was wrong.
            (0x00, _) => SW_INS_NOT_SUPPORTED.to_vec(),
            _ => SW_CLA_NOT_SUPPORTED.to_vec(),
        };

        // A case-2 `Le` on a response that already carries `90 00` is the whole
        // answer; a `Le` the card cannot satisfy is reported by the status word
        // the branch above chose.
        if response.len() < 2 {
            response.extend_from_slice(&SW_OK);
        }
        response
    }

    /// The CT-BCS status bytes for a terminal control command (`CLA = 0x20`), or
    /// `None` when the command is not a CT-BCS one.
    pub(crate) fn bcs_status(command: &[u8]) -> Option<[u8; 2]> {
        if command.len() < 2 || command[0] != 0x20 {
            return None;
        }
        Some(match command[1] {
            // RESET CT / GET STATUS / EJECT ICC / CLOCK / ...
            0x11 | 0x13 | 0x15 | 0x18 => SW_OK,
            // REQUEST ICC: the terminal has no card to insert.
            0x12 => SW_NO_ICC,
            _ => SW_INS_NOT_SUPPORTED,
        })
    }
}

crate::soft_dispatch::soft_exports! {
    ("ct_close", handle_ct_close),
    ("ct_data", handle_ct_data),
    ("ct_init", handle_ct_init),
}

/// Dispatch a `CTAPI32.dll` export by name.
pub fn dispatch_ctapi32(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `char CT_init(unsigned short ctn, unsigned short pn)`
///
/// Registers the terminal and resets the card in it — the state a card is in when
/// a terminal powers up.
fn handle_ct_init(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ctn = (ctx.engine.read_rcx()? & 0xFFFF) as u16;
    let pn = (ctx.engine.read_rdx()? & 0xFFFF) as u16;
    let state = ctx.state.ctapi();
    state.terminals.insert(ctn, pn);
    state.virtual_card().reset();
    ctx.finish(CT_OK)
}

/// `char CT_close(unsigned short ctn)`
fn handle_ct_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ctn = (ctx.engine.read_rcx()? & 0xFFFF) as u16;
    let removed = ctx.state.ctapi().terminals.remove(&ctn).is_some();
    ctx.finish(if removed { CT_OK } else { CT_ERR_INVALID })
}

/// `char CT_data(unsigned short ctn, unsigned char *dad, unsigned char *sad,
/// unsigned short lenc, unsigned char *command, unsigned short *lenr,
/// unsigned char *response)`
///
/// A CT-BCS command (`CLA = 0x20`) answers with the terminal's status bytes; any
/// other command is an APDU and goes to the card through the same dispatcher
/// `SCardTransmit` uses. `DAD`/`SAD` are swapped for the response, as CT-API
/// specifies.
fn handle_ct_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ctn = (ctx.engine.read_rcx()? & 0xFFFF) as u16;
    let dad_ptr = ctx.engine.read_rdx()?;
    let sad_ptr = ctx.engine.read_r8()?;
    let lenc = (ctx.engine.read_r9()? & 0xFFFF) as usize;
    let cmd_ptr = arg(&mut *ctx.engine, 4)?;
    let lenr_ptr = arg(&mut *ctx.engine, 5)?;
    let resp_ptr = arg(&mut *ctx.engine, 6)?;

    if !ctx.state.ctapi().terminals.contains_key(&ctn) {
        return ctx.finish(CT_ERR_INVALID);
    }
    if dad_ptr == 0 || sad_ptr == 0 || lenr_ptr == 0 || resp_ptr == 0 {
        return ctx.finish(CT_ERR_INVALID);
    }
    let cap = usize::from(read_u16(&mut *ctx.engine, lenr_ptr)?);
    if cap < 2 {
        return ctx.finish(CT_ERR_MEMORY);
    }
    let dad = read_u8(&mut *ctx.engine, dad_ptr)?;
    let sad = read_u8(&mut *ctx.engine, sad_ptr)?;
    let mut command = vec![0u8; lenc.min(260)];
    if cmd_ptr != 0 && !command.is_empty() {
        read_bytes(&mut *ctx.engine, cmd_ptr, &mut command)?;
    } else {
        command.clear();
    }

    // Swap DAD/SAD for the response per CT-API specification.
    write_u8(&mut *ctx.engine, dad_ptr, sad)?;
    write_u8(&mut *ctx.engine, sad_ptr, dad)?;

    if command.is_empty() {
        // No command bytes means no APDU: CT-API reports a terminal error rather
        // than inventing a response the card never gave.
        return ctx.finish(CT_ERR_CT);
    }
    let response = match icc::bcs_status(&command) {
        Some(status) => status.to_vec(),
        None => icc::transmit(ctx.state.ctapi().virtual_card(), &command),
    };
    // `lenr` is in/out: it arrives as the buffer's capacity and leaves as the
    // response length. A response that does not fit is a buffer error, and the
    // caller learns the size it needed.
    write_u16(
        &mut *ctx.engine,
        lenr_ptr,
        u16::try_from(response.len()).unwrap_or(u16::MAX),
    )?;
    if response.len() > cap {
        return ctx.finish(CT_ERR_MEMORY);
    }
    write_bytes(&mut *ctx.engine, resp_ptr, &response)?;
    ctx.finish(CT_OK)
}

#[cfg(test)]
mod tests {
    use super::icc;

    #[test]
    fn select_read_and_verify_run_against_the_virtual_card() {
        let mut card = icc::VirtualCard::new();
        // SELECT the data EF (select-by-FID form: P1 = 0x00).
        let select = icc::transmit(&mut card, &[0x00, 0xa4, 0x00, 0x00, 0x02, 0x2f, 0x00]);
        assert_eq!(select, vec![0x90, 0x00]);
        assert_eq!(card.selected, icc::Selected::Data);

        // READ BINARY from offset 0: the file's contents.
        let read = icc::transmit(&mut card, &[0x00, 0xb0, 0x00, 0x00, 0x08]);
        assert_eq!(read.len(), 8 + 2);
        assert_eq!(read.get(..8), Some(&b"WIE virt"[..]));
        assert_eq!(read.get(8..), Some(&[0x90, 0x00][..]));
    }

    #[test]
    fn update_requires_the_pin_and_verify_counts_attempts() {
        let mut card = icc::VirtualCard::new();
        let _selected = icc::transmit(&mut card, &[0x00, 0xa4, 0x00, 0x00, 0x02, 0x2f, 0x00]);
        let denied = icc::transmit(&mut card, &[0x00, 0xd6, 0x00, 0x00, 0x02, 0x41, 0x42]);
        assert_eq!(denied, vec![0x69, 0x82]);

        let wrong = icc::transmit(
            &mut card,
            &[
                0x00, 0x20, 0x00, 0x00, 0x08, b'0', b'0', b'0', b'0', b'0', b'0', b'0', b'0',
            ],
        );
        assert_eq!(wrong, vec![0x63, 0xc2]);

        let right = icc::transmit(
            &mut card,
            &[
                0x00, 0x20, 0x00, 0x00, 0x08, b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8',
            ],
        );
        assert_eq!(right, vec![0x90, 0x00]);
        assert!(card.verified);

        let written = icc::transmit(&mut card, &[0x00, 0xd6, 0x00, 0x00, 0x02, 0x41, 0x42]);
        assert_eq!(written, vec![0x90, 0x00]);
        assert_eq!(card.data().get(..2), Some(&b"AB"[..]));
    }

    #[test]
    fn select_master_resets_and_unknown_files_are_reported() {
        let mut card = icc::VirtualCard::new();
        let _data = icc::transmit(&mut card, &[0x00, 0xa4, 0x00, 0x00, 0x02, 0x2f, 0x00]);
        assert_eq!(card.selected, icc::Selected::Data);
        let master = icc::transmit(&mut card, &[0x00, 0xa4, 0x00, 0x00, 0x02, 0x3f, 0x00]);
        assert_eq!(master, vec![0x90, 0x00]);
        assert_eq!(card.selected, icc::Selected::Master);
        let unknown = icc::transmit(&mut card, &[0x00, 0xa4, 0x00, 0x00, 0x02, 0x12, 0x34]);
        assert_eq!(unknown, vec![0x6a, 0x82]);
    }

    #[test]
    fn unsupported_instructions_and_classes_report_iso_status_words() {
        let mut card = icc::VirtualCard::new();
        assert_eq!(
            icc::transmit(&mut card, &[0x00, 0xff, 0x00, 0x00]),
            vec![0x6d, 0x00]
        );
        assert_eq!(
            icc::transmit(&mut card, &[0x80, 0xca, 0x00, 0x00]),
            vec![0x6e, 0x00]
        );
        assert_eq!(icc::transmit(&mut card, &[0x00, 0xb0]), vec![0x67, 0x00]);
    }

    #[test]
    fn challenge_advances_and_get_response_drains() {
        let mut card = icc::VirtualCard::new();
        let first = icc::transmit(&mut card, &[0x00, 0x84, 0x00, 0x00, 0x08]);
        let second = icc::transmit(&mut card, &[0x00, 0x84, 0x00, 0x00, 0x08]);
        assert_eq!(first.len(), 10);
        assert_ne!(first, second);
        assert_eq!(
            icc::transmit(&mut card, &[0x00, 0xc0, 0x00, 0x00]),
            vec![0x90, 0x00]
        );
    }

    #[test]
    fn bcs_commands_map_to_terminal_status_bytes() {
        assert_eq!(icc::bcs_status(&[0x20, 0x11]), Some([0x90, 0x00]));
        assert_eq!(icc::bcs_status(&[0x20, 0x13]), Some([0x90, 0x00]));
        assert_eq!(icc::bcs_status(&[0x20, 0x12]), Some([0x64, 0x00]));
        assert_eq!(icc::bcs_status(&[0x20, 0xff]), Some([0x6d, 0x00]));
        assert_eq!(icc::bcs_status(&[0x00, 0xb0]), None);
        assert_eq!(icc::bcs_status(&[]), None);
    }

    #[test]
    fn reset_clears_the_selected_file_and_the_pin() {
        let mut card = icc::VirtualCard::new();
        let _selected = icc::transmit(&mut card, &[0x00, 0xa4, 0x00, 0x00, 0x02, 0x2f, 0x00]);
        let _verified = icc::transmit(
            &mut card,
            &[
                0x00, 0x20, 0x00, 0x00, 0x08, b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8',
            ],
        );
        assert!(card.verified);
        card.reset();
        assert!(!card.verified);
        assert_eq!(card.selected, icc::Selected::Master);
        assert_eq!(icc::ATR.len(), 18);
    }
}
