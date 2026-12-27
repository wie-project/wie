//! The account names of SIDs, as `LsaLookupSids` answers them. .NET asks here
//! for the user it runs as.
//!
//! shortcut: names to SIDs (`LsaLookupNames2`) is not served; add it when a
//! program resolves an account by name.

use super::security::{read_sid, store_block};
use super::{Context, HandlerContext, Result, WinApiHandlerResult, write_guest_u64};

const STATUS_SUCCESS: u64 = 0;
const STATUS_SOME_NOT_MAPPED: u64 = 0x107;
const STATUS_INVALID_PARAMETER: u64 = 0xC000_000D;
const STATUS_NONE_MAPPED: u64 = 0xC000_0073;
/// What every policy handle is: there is one policy.
const POLICY_HANDLE: u64 = 0x4C53_0001;

/// `SID_NAME_USE`.
const SID_TYPE_USER: u32 = 1;
const SID_TYPE_ALIAS: u32 = 4;
const SID_TYPE_WELL_KNOWN_GROUP: u32 = 5;
const SID_TYPE_UNKNOWN: u32 = 8;

/// The synthetic user SID `S-1-5-1000`.
pub(super) const USER_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 0xE8, 0x03, 0, 0];

/// The domain, name and kind of the account `sid`.
fn account_of(sid: &[u8]) -> Option<(String, &'static str, u32)> {
    if sid == USER_SID {
        let computer = crate::kernel32::misc::netbios_name();
        return Some((computer, crate::state::GUEST_USER_NAME, SID_TYPE_USER));
    }
    let (header, rest) = sid.split_at_checked(8)?;
    let words: Vec<u32> = rest
        .chunks_exact(4)
        .filter_map(|word| Some(u32::from_le_bytes(word.try_into().ok()?)))
        .collect();
    let (domain, name, kind) = match (header.last()?, words.as_slice()) {
        (1, [0]) => ("", "Everyone", SID_TYPE_WELL_KNOWN_GROUP),
        (5, [4]) => ("NT AUTHORITY", "INTERACTIVE", SID_TYPE_WELL_KNOWN_GROUP),
        (5, [11]) => (
            "NT AUTHORITY",
            "Authenticated Users",
            SID_TYPE_WELL_KNOWN_GROUP,
        ),
        (5, [18]) => ("NT AUTHORITY", "SYSTEM", SID_TYPE_WELL_KNOWN_GROUP),
        (5, [32, 544]) => ("BUILTIN", "Administrators", SID_TYPE_ALIAS),
        (5, [32, 545]) => ("BUILTIN", "Users", SID_TYPE_ALIAS),
        _ => return None,
    };
    Some((domain.to_owned(), name, kind))
}

/// `NTSTATUS LsaOpenPolicy(PLSA_UNICODE_STRING, PLSA_OBJECT_ATTRIBUTES,
/// ACCESS_MASK, PLSA_HANDLE)`.
pub(super) fn handle_open_policy(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle_va = ctx.engine.read_r9()?;
    if handle_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    write_guest_u64(ctx.engine, handle_va, POLICY_HANDLE)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS LsaClose(LSA_HANDLE)`.
pub(super) fn handle_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS LsaFreeMemory(PVOID)`.
pub(super) fn handle_free_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    // `LocalFree` answers NULL where this answers success.
    crate::kernel32::handle_local_free(ctx)
}

/// `NTSTATUS LsaLookupSids(LSA_HANDLE, ULONG Count, PSID *Sids,
/// PLSA_REFERENCED_DOMAIN_LIST *Domains, PLSA_TRANSLATED_NAME *Names)`.
///
/// Both results are one block each, their strings behind the records.
pub(super) fn handle_lookup_sids(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    /// Windows takes no more at once.
    const MOST: u64 = 20_480;
    let count = ctx.engine.read_rdx()? & 0xffff_ffff;
    let sids_va = ctx.engine.read_r8()?;
    let domains_out = ctx.engine.read_r9()?;
    let names_out = crate::win64_args::arg(ctx.engine, 4)?;
    if sids_va == 0 || domains_out == 0 || names_out == 0 || count > MOST {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let mut accounts = Vec::new();
    for index in 0..count {
        let sid_va = crate::guest_memory::read_u64(ctx.engine, sids_va + 8 * index)?;
        let account = read_sid(ctx.engine, sid_va).and_then(|sid| account_of(&sid));
        accounts.push(account);
    }

    let heap = std::sync::Arc::clone(&ctx.state.heap_state.heap);
    // Built twice: the strings are named by address, which the block has only
    // once its size is known.
    let mut store = |build: &dyn Fn(u64) -> Vec<u8>, out: u64| -> Result<()> {
        let block = store_block(ctx.engine, &heap, &build(0));
        anyhow::ensure!(block != 0, "no guest memory for LsaLookupSids");
        ctx.engine
            .mem_write(block, &build(block))
            .context("LsaLookupSids result")?;
        write_guest_u64(ctx.engine, out, block)
    };
    let domains = domains_of(&accounts);
    store(&|base| domain_list(&domains, base), domains_out)?;
    store(
        &|base| translated_names(&accounts, &domains, base),
        names_out,
    )?;
    let known = accounts.iter().flatten().count();
    ctx.finish(if known == accounts.len() {
        STATUS_SUCCESS
    } else if known == 0 {
        STATUS_NONE_MAPPED
    } else {
        STATUS_SOME_NOT_MAPPED
    })
}

type Account = Option<(String, &'static str, u32)>;

/// The domains of `accounts`, each once.
fn domains_of(accounts: &[Account]) -> Vec<&str> {
    let mut domains = Vec::new();
    for (domain, ..) in accounts.iter().flatten() {
        if !domains.contains(&domain.as_str()) {
            domains.push(domain.as_str());
        }
    }
    domains
}

/// Records of a fixed size with `LSA_UNICODE_STRING`s among them, and behind
/// all records the characters those strings name.
struct Records {
    base: u64,
    records: Vec<u8>,
    /// Bytes all records take: where the characters start.
    text_at: usize,
    text: Vec<u8>,
}

impl Records {
    fn new(base: u64, text_at: usize) -> Self {
        Self {
            base,
            records: Vec::new(),
            text_at,
            text: Vec::new(),
        }
    }

    fn word(&mut self, value: u64) {
        self.records.extend_from_slice(&value.to_le_bytes());
    }

    fn string(&mut self, text: &str) {
        let units: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        // Length and MaximumLength, in bytes.
        let length = u64::try_from(units.len()).unwrap_or(0);
        let at = u64::try_from(self.text_at + self.text.len()).unwrap_or(0);
        self.word(length | length << 16);
        self.word(self.base + at);
        self.text.extend_from_slice(&units);
    }

    fn finish(mut self) -> Vec<u8> {
        self.records.append(&mut self.text);
        self.records
    }
}

/// `LSA_REFERENCED_DOMAIN_LIST` and its `LSA_TRUST_INFORMATION` array.
fn domain_list(domains: &[&str], base: u64) -> Vec<u8> {
    const HEADER: usize = 24;
    let mut out = Records::new(base, HEADER + 24 * domains.len());
    let count = u64::try_from(domains.len()).unwrap_or(0);
    out.word(count);
    out.word(base + 24);
    out.word(count);
    for domain in domains {
        out.string(domain);
        out.word(0); // Sid
    }
    out.finish()
}

/// The `LSA_TRANSLATED_NAME` array.
fn translated_names(accounts: &[Account], domains: &[&str], base: u64) -> Vec<u8> {
    let mut out = Records::new(base, 32 * accounts.len());
    for account in accounts {
        let (domain, name, kind) = match account {
            Some((domain, name, kind)) => (domain.as_str(), *name, *kind),
            None => ("", "", SID_TYPE_UNKNOWN),
        };
        let index = account
            .as_ref()
            .and_then(|_| domains.iter().position(|known| *known == domain))
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(u32::MAX);
        out.word(u64::from(kind));
        out.string(name);
        out.word(u64::from(index));
    }
    out.finish()
}

#[cfg(test)]
#[expect(clippy::indexing_slicing, reason = "tests index records they sized")]
mod tests {
    use super::*;

    #[test]
    fn the_user_and_the_well_known_groups_have_names() {
        let (domain, name, kind) = account_of(&USER_SID).unwrap();
        assert_eq!((name, kind), ("WIE", SID_TYPE_USER));
        assert_eq!(domain, crate::kernel32::misc::netbios_name());
        let administrators = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 2, 0, 0];
        assert_eq!(account_of(&administrators).unwrap().1, "Administrators");
        assert_eq!(account_of(&[1, 1, 0, 0, 0, 0, 0, 5, 99, 0, 0, 0]), None);
        assert_eq!(account_of(&[1]), None);
    }

    #[test]
    fn translated_names_have_the_sdk_layout() {
        let accounts = [None, Some(("PC".to_owned(), "WIE", SID_TYPE_USER))];
        let domains = domains_of(&accounts);
        assert_eq!(domains, ["PC"]);
        let out = translated_names(&accounts, &domains, 0x1000);
        assert_eq!(out[0], 8, "unknown");
        assert_eq!(out[24..28], [0xFF; 4], "in no domain");
        assert_eq!((out[32], out[40], out[42]), (1, 6, 6));
        assert_eq!(out[48..50], [0x40, 0x10], "behind both records");
        assert_eq!(out[56..60], [0; 4]);
        assert_eq!(out[64..70], [b'W', 0, b'I', 0, b'E', 0]);
        let list = domain_list(&domains, 0x1000);
        assert_eq!((list[0], list[8], list[16], list[24]), (1, 0x18, 1, 4));
        assert_eq!(list[32..34], [0x30, 0x10]);
        assert_eq!(list[48..52], [b'P', 0, b'C', 0]);
    }
}
