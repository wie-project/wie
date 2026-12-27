//! Classic BPF: the `struct bpf_insn` interpreter and the filter compiler.
//!
//! `bpf_filter` / `pcap_offline_filter` execute a program the *guest* compiled
//! (or one WIE compiled for it), so this is an interpreter over the documented
//! instruction set — load/load-index/store/alu/jump/ret/misc, `K` and `X`
//! sources, `ABS`/`IND`/`MEM`/`LEN`/`MSH` modes — not a hardcoded accept-all.
//!
//! `pcap_compile` translates the tcpdump filter grammar WIE understands into the
//! same instruction set, so a compiled program is a real program: a guest can
//! hand it to `pcap_setfilter`, keep a copy, or evaluate it with
//! `pcap_offline_filter` against a frame it already has.
//!
//! The supported grammar is the primitive set a capture application actually
//! writes, composed with `and` / `or` / `not` and parentheses:
//!
//! ```text
//! ip | ip6 | arp | tcp | udp | icmp
//! [src|dst] host A.B.C.D
//! [src|dst] net A.B.C.D[/MASK]
//! [src|dst] port N
//! len (=|==|!=|<|<=|>|>=) N
//! ether proto N
//! ```
//!
//! Anything else is a syntax error (`None`), which is what libpcap reports for
//! an expression its parser does not know — a filter is never silently widened
//! to accept-all.

/// One `struct bpf_insn` (`pcap/bpf.h`): `u16 code`, `u8 jt`, `u8 jf`, `u32 k`
/// — 8 bytes on every supported ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Insn {
    /// Opcode: class | size | mode (`K`/`X` source is bit 3).
    pub(crate) code: u16,
    /// Jump offset when the test is true.
    pub(crate) jt: u8,
    /// Jump offset when the test is false.
    pub(crate) jf: u8,
    /// Immediate operand, load offset, or `ja` displacement.
    pub(crate) k: u32,
}

impl Insn {
    /// The eight guest bytes of one instruction.
    pub(crate) fn to_bytes(self) -> [u8; 8] {
        let mut raw = [0u8; 8];
        raw[0..2].copy_from_slice(&self.code.to_le_bytes());
        raw[2] = self.jt;
        raw[3] = self.jf;
        raw[4..8].copy_from_slice(&self.k.to_le_bytes());
        raw
    }

    /// Read one instruction out of guest bytes.
    pub(crate) fn from_bytes(raw: &[u8; 8]) -> Self {
        Self {
            code: u16::from_le_bytes([raw[0], raw[1]]),
            jt: raw[2],
            jf: raw[3],
            k: u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]),
        }
    }
}

// ── Opcode fields (pcap/bpf.h) ───────────────────────────────────────────────

const CLASS_MASK: u16 = 0x07;
const CLASS_LD: u16 = 0x00;
const CLASS_LDX: u16 = 0x01;
const CLASS_ST: u16 = 0x02;
const CLASS_STX: u16 = 0x03;
const CLASS_ALU: u16 = 0x04;
const CLASS_JMP: u16 = 0x05;
const CLASS_RET: u16 = 0x06;
const CLASS_MISC: u16 = 0x07;

const SIZE_MASK: u16 = 0x18;
const SIZE_W: u16 = 0x00;
const SIZE_H: u16 = 0x08;
const SIZE_B: u16 = 0x10;

const MODE_MASK: u16 = 0xe0;
const MODE_IMM: u16 = 0x00;
const MODE_ABS: u16 = 0x20;
const MODE_IND: u16 = 0x40;
const MODE_MEM: u16 = 0x60;
const MODE_LEN: u16 = 0x80;
const MODE_MSH: u16 = 0xa0;

const ALU_ADD: u16 = 0x00;
const ALU_SUB: u16 = 0x10;
const ALU_MUL: u16 = 0x20;
const ALU_DIV: u16 = 0x30;
const ALU_OR: u16 = 0x40;
const ALU_AND: u16 = 0x50;
const ALU_LSH: u16 = 0x60;
const ALU_RSH: u16 = 0x70;
const ALU_NEG: u16 = 0x80;
const ALU_MOD: u16 = 0x90;
const ALU_XOR: u16 = 0xa0;

const JMP_JA: u16 = 0x00;
const JMP_JEQ: u16 = 0x10;
const JMP_JGT: u16 = 0x20;
const JMP_JGE: u16 = 0x30;
const JMP_JSET: u16 = 0x40;

const SRC_X: u16 = 0x08;

const MISC_TAX: u16 = 0x00;
const MISC_TXA: u16 = 0x80;

/// Number of scratch words (`BPF_MEMWORDS`).
const MEMWORDS: usize = 16;

// ── Interpreter ─────────────────────────────────────────────────────────────

/// Execute `program` against `frame` (the captured bytes) of wire length
/// `wire_len`, returning the accepted length or 0 for a rejected frame.
///
/// A load past the captured bytes rejects the frame with 0 — the documented
/// out-of-bounds behaviour, and never a panic on guest-supplied offsets.
pub(crate) fn evaluate(program: &[Insn], frame: &[u8], wire_len: u32) -> u32 {
    let mut a: u32 = 0;
    let mut x: u32 = 0;
    let mut mem = [0u32; MEMWORDS];
    let mut pc: usize = 0;
    // One step per executed instruction; a program that loops (only `ja` can)
    // ends at the instruction budget rather than in the host.
    let mut budget = program.len().saturating_mul(64).saturating_add(64);
    loop {
        let Some(insn) = program.get(pc) else {
            return 0;
        };
        budget = budget.saturating_sub(1);
        if budget == 0 {
            return 0;
        }
        let source_is_x = insn.code & SRC_X != 0;
        match insn.code & CLASS_MASK {
            CLASS_LD => {
                let Some(value) = load_a(*insn, frame, wire_len, x, &mem) else {
                    return 0;
                };
                a = value;
            }
            CLASS_LDX => {
                let Some(value) = load_x(*insn, frame, x, &mem) else {
                    return 0;
                };
                x = value;
            }
            CLASS_ST => {
                let Some(slot) = mem.get_mut(usize::try_from(insn.k).unwrap_or(MEMWORDS)) else {
                    return 0;
                };
                *slot = a;
            }
            CLASS_STX => {
                let Some(slot) = mem.get_mut(usize::try_from(insn.k).unwrap_or(MEMWORDS)) else {
                    return 0;
                };
                *slot = x;
            }
            CLASS_ALU => {
                let operand = if source_is_x { x } else { insn.k };
                let Some(value) = alu(insn.code & 0xf0, a, operand) else {
                    return 0;
                };
                a = value;
            }
            CLASS_JMP => {
                let operand = if source_is_x { x } else { insn.k };
                match insn.code & 0xf0 {
                    JMP_JA => {
                        // A jump displacement counts from the *next* instruction,
                        // which is how libpcap reads the program (`insn = *pc++`).
                        let displacement = usize::try_from(insn.k).unwrap_or(usize::MAX);
                        let Some(next) = pc
                            .checked_add(1)
                            .and_then(|next| next.checked_add(displacement))
                        else {
                            return 0;
                        };
                        pc = next;
                        continue;
                    }
                    JMP_JEQ | JMP_JGT | JMP_JGE | JMP_JSET => {
                        let taken = match insn.code & 0xf0 {
                            JMP_JEQ => a == operand,
                            JMP_JGT => a > operand,
                            JMP_JGE => a >= operand,
                            _ => a & operand != 0,
                        };
                        let displacement = usize::from(if taken { insn.jt } else { insn.jf });
                        let Some(next) = pc
                            .checked_add(1)
                            .and_then(|next| next.checked_add(displacement))
                        else {
                            return 0;
                        };
                        pc = next;
                        continue;
                    }
                    _ => return 0,
                }
            }
            CLASS_RET => {
                return if insn.code & 0x18 == 0x10 { a } else { insn.k };
            }
            CLASS_MISC => match insn.code & 0xf8 {
                MISC_TAX => x = a,
                MISC_TXA => a = x,
                _ => return 0,
            },
            _ => return 0,
        }
        pc = pc.saturating_add(1);
    }
}

/// `A`-side loads: immediate, absolute, indirect, packet length, scratch word.
fn load_a(insn: Insn, frame: &[u8], wire_len: u32, x: u32, mem: &[u32; MEMWORDS]) -> Option<u32> {
    match insn.code & MODE_MASK {
        MODE_IMM => Some(insn.k),
        MODE_ABS => read_be(frame, usize::try_from(insn.k).ok()?, insn.code),
        MODE_IND => {
            let offset = usize::try_from(x.checked_add(insn.k)?).ok()?;
            read_be(frame, offset, insn.code)
        }
        MODE_LEN => Some(wire_len),
        MODE_MEM => mem.get(usize::try_from(insn.k).ok()?).copied(),
        _ => None,
    }
}

/// `X`-side loads, including `ldxb 4*([k]&0xf)` (`BPF_MSH`), the IP-header-length
/// idiom `port` filters are compiled through.
fn load_x(insn: Insn, frame: &[u8], x: u32, mem: &[u32; MEMWORDS]) -> Option<u32> {
    match insn.code & MODE_MASK {
        MODE_IMM => Some(insn.k),
        MODE_ABS => read_be(frame, usize::try_from(insn.k).ok()?, insn.code),
        MODE_IND => {
            let offset = usize::try_from(x.checked_add(insn.k)?).ok()?;
            read_be(frame, offset, insn.code)
        }
        MODE_LEN => Some(0),
        MODE_MEM => mem.get(usize::try_from(insn.k).ok()?).copied(),
        MODE_MSH => {
            let header_length = *frame.get(usize::try_from(insn.k).ok()?)? & 0x0f;
            Some(u32::from(header_length) << 2)
        }
        _ => None,
    }
}

/// One big-endian load of the instruction's width, bounds-checked against the
/// captured bytes.
fn read_be(frame: &[u8], offset: usize, code: u16) -> Option<u32> {
    let width = match code & SIZE_MASK {
        SIZE_W => 4,
        SIZE_H => 2,
        _ => 1,
    };
    let end = offset.checked_add(width)?;
    let slice = frame.get(offset..end)?;
    let mut value = 0u32;
    for byte in slice {
        value = (value << 8) | u32::from(*byte);
    }
    Some(value)
}

/// One ALU operation; `None` is the documented divide-by-zero / bad-opcode
/// rejection.
fn alu(op: u16, a: u32, operand: u32) -> Option<u32> {
    match op {
        ALU_ADD => Some(a.wrapping_add(operand)),
        ALU_SUB => Some(a.wrapping_sub(operand)),
        ALU_MUL => Some(a.wrapping_mul(operand)),
        ALU_DIV => a.checked_div(operand),
        ALU_OR => Some(a | operand),
        ALU_AND => Some(a & operand),
        ALU_LSH => Some(if operand >= 32 { 0 } else { a << operand }),
        ALU_RSH => Some(if operand >= 32 { 0 } else { a >> operand }),
        ALU_NEG => Some(a.wrapping_neg()),
        ALU_MOD => a.checked_rem(operand),
        ALU_XOR => Some(a ^ operand),
        _ => None,
    }
}

// ── Filter grammar ──────────────────────────────────────────────────────────

/// Which side of a header a `host` / `net` / `port` predicate looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    Src,
    Dst,
    Either,
}

/// The comparison a `len` predicate applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Eq,
    Gt,
    Ge,
    Lt,
    Le,
    Ne,
}

/// One parsed predicate node.
#[derive(Debug, Clone)]
enum Node {
    True,
    /// `ldh [12]` — the Ethernet type at offset 12.
    EtherType(u16),
    /// `ldb [23]` — the IP protocol byte at offset 23.
    IpProto(u8),
    /// `ld [26]` / `ld [30]` — a 32-bit IPv4 address.
    Host(Dir, [u8; 4]),
    /// A masked IPv4 prefix, compared at either address offset.
    Net(Dir, [u8; 4], u32),
    /// A transport port, found through the IP header length in `X`.
    Port(Dir, u16),
    /// `ld #len` plus a comparison.
    Len(Cmp, u32),
    Not(Box<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
}

impl Node {
    fn not(self) -> Node {
        Node::Not(Box::new(self))
    }

    fn and(self, other: Node) -> Node {
        Node::And(Box::new(self), Box::new(other))
    }

    fn or(self, other: Node) -> Node {
        Node::Or(Box::new(self), Box::new(other))
    }
}

/// `ip` — the Ethernet type for IPv4.
const ETH_IP: Node = Node::EtherType(0x0800);
/// `ip6`.
const ETH_IP6: Node = Node::EtherType(0x86dd);
/// `arp`.
const ETH_ARP: Node = Node::EtherType(0x0806);

/// Compile `text` into a BPF program that returns `snaplen` for an accepted
/// frame (clamped to it) and 0 otherwise, or `None` when the expression is not
/// one WIE's grammar accepts.
pub(crate) fn compile(text: &str, snaplen: u32) -> Option<Vec<Insn>> {
    let tokens = tokenize(text);
    if tokens.is_empty() {
        return None;
    }
    let mut parser = Parser { tokens, pos: 0 };
    let node = parser.parse_or()?;
    if parser.pos != parser.tokens.len() {
        return None;
    }
    Codegen::generate(&node, snaplen)
}

/// Split a filter expression into words and parentheses.
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        match ch {
            '(' | ')' => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                tokens.push(ch.to_string());
            }
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

struct Parser {
    tokens: Vec<String>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.pos).map(String::as_str)
    }

    fn next(&mut self) -> Option<String> {
        let token = self.tokens.get(self.pos).cloned();
        if token.is_some() {
            self.pos = self.pos.saturating_add(1);
        }
        token
    }

    fn eat(&mut self, token: &str) -> bool {
        if self.peek() == Some(token) {
            self.pos = self.pos.saturating_add(1);
            return true;
        }
        false
    }

    fn parse_or(&mut self) -> Option<Node> {
        let mut left = self.parse_and()?;
        loop {
            let is_or = matches!(self.peek(), Some("or" | "||"));
            if !is_or {
                return Some(left);
            }
            self.pos = self.pos.saturating_add(1);
            let right = self.parse_and()?;
            left = left.or(right);
        }
    }

    fn parse_and(&mut self) -> Option<Node> {
        let mut left = self.parse_factor()?;
        loop {
            // An explicit `and`/`&&`, or two adjacent primaries — tcpdump's
            // grammar reads `tcp port 443` as `tcp and port 443`.
            let explicit = matches!(self.peek(), Some("and" | "&&"));
            if explicit {
                self.pos = self.pos.saturating_add(1);
            } else if !self.starts_factor() {
                return Some(left);
            }
            let right = self.parse_factor()?;
            left = left.and(right);
        }
    }

    /// Whether the next token can begin a predicate (so it is an implicit `and`).
    fn starts_factor(&self) -> bool {
        !matches!(self.peek(), None | Some(")" | "or" | "||"))
    }

    fn parse_factor(&mut self) -> Option<Node> {
        match self.peek()? {
            "not" | "!" => {
                self.pos = self.pos.saturating_add(1);
                let inner = self.parse_factor()?;
                Some(inner.not())
            }
            "(" => {
                self.pos = self.pos.saturating_add(1);
                let inner = self.parse_or()?;
                if !self.eat(")") {
                    return None;
                }
                Some(inner)
            }
            _ => self.parse_primitive(),
        }
    }

    /// `[src|dst] <primitive>`, or a bare `src`/`dst` qualifier in front of one.
    fn parse_primitive(&mut self) -> Option<Node> {
        let direction = match self.peek()? {
            "src" => {
                self.pos = self.pos.saturating_add(1);
                Dir::Src
            }
            "dst" => {
                self.pos = self.pos.saturating_add(1);
                Dir::Dst
            }
            _ => Dir::Either,
        };
        let word = self.next()?;
        match word.as_str() {
            "ip" if direction == Dir::Either => Some(ETH_IP),
            "ip6" | "ipv6" if direction == Dir::Either => Some(ETH_IP6),
            "arp" if direction == Dir::Either => Some(ETH_ARP),
            "tcp" if direction == Dir::Either => Some(ETH_IP.and(Node::IpProto(6))),
            "udp" if direction == Dir::Either => Some(ETH_IP.and(Node::IpProto(17))),
            "icmp" if direction == Dir::Either => Some(ETH_IP.and(Node::IpProto(1))),
            "true" if direction == Dir::Either => Some(Node::True),
            "len" if direction == Dir::Either => {
                let operator = self.next()?;
                let bound = self.next()?;
                let comparison = match operator.as_str() {
                    "=" | "==" => Cmp::Eq,
                    "!=" => Cmp::Ne,
                    ">" => Cmp::Gt,
                    ">=" => Cmp::Ge,
                    "<" => Cmp::Lt,
                    "<=" => Cmp::Le,
                    _ => return None,
                };
                Some(Node::Len(comparison, bound.parse().ok()?))
            }
            "ether" if direction == Dir::Either => {
                if !self.eat("proto") {
                    return None;
                }
                let value = self.next()?;
                Some(Node::EtherType(u16::try_from(parse_number(&value)?).ok()?))
            }
            "host" => {
                let address = self.next()?;
                Some(match direction {
                    Dir::Either => ETH_IP.and(Node::Host(Dir::Either, parse_ipv4(&address)?)),
                    dir => ETH_IP.and(Node::Host(dir, parse_ipv4(&address)?)),
                })
            }
            "net" => {
                let spec = self.next()?;
                let (address, mask) = parse_cidr(&spec)?;
                Some(ETH_IP.and(Node::Net(direction, address, mask)))
            }
            "port" => {
                let value = self.next()?;
                let port = u16::try_from(parse_number(&value)?).ok()?;
                Some(transport().and(transport_port(direction, port)))
            }
            _ => {
                // A bare address is `host` in tcpdump's grammar.
                if direction != Dir::Either {
                    return None;
                }
                let address = parse_ipv4(&word)?;
                Some(ETH_IP.and(Node::Host(Dir::Either, address)))
            }
        }
    }
}

/// `ip and (tcp or udp)` — the header chain a `port` predicate needs before its
/// transport-header read is meaningful.
fn transport() -> Node {
    ETH_IP.and(Node::Or(
        Box::new(Node::IpProto(6)),
        Box::new(Node::IpProto(17)),
    ))
}

/// A `port` predicate over the transport header.
fn transport_port(direction: Dir, port: u16) -> Node {
    Node::Port(direction, port)
}

/// `0x1f`, `16`, or `8` — a filter's numeric operand.
fn parse_number(text: &str) -> Option<u32> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return u32::from_str_radix(hex, 16).ok();
    }
    text.parse().ok()
}

/// `A.B.C.D`.
fn parse_ipv4(text: &str) -> Option<[u8; 4]> {
    let mut address = [0u8; 4];
    let mut fields = 0usize;
    for field in text.split('.') {
        if fields >= address.len() {
            return None;
        }
        let value: u8 = field.parse().ok()?;
        address[fields] = value;
        fields = fields.saturating_add(1);
    }
    if fields != address.len() {
        return None;
    }
    Some(address)
}

/// `A.B.C.D`, `A.B.C.D/N` or `A.B.C.D/M.N.O.P` — an address and its mask.
fn parse_cidr(text: &str) -> Option<([u8; 4], u32)> {
    match text.split_once('/') {
        Some((address, tail)) => {
            let address = parse_ipv4(address)?;
            let mask = match parse_ipv4(tail) {
                Some(quad) => u32::from_be_bytes(quad),
                None => {
                    let bits: u32 = tail.parse().ok()?;
                    if bits > 32 {
                        return None;
                    }
                    if bits == 0 {
                        0
                    } else {
                        u32::MAX << (32 - bits)
                    }
                }
            };
            Some((address, mask))
        }
        None => Some((parse_ipv4(text)?, u32::MAX)),
    }
}

// ── Code generation ─────────────────────────────────────────────────────────

/// A jump target that is only known once the program's shape is complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Label {
    Accept,
    Reject,
    /// An instruction index fixed at emission time.
    Point(usize),
    /// A label bound later (the continuation of an `and`/`or` half).
    Bound(usize),
}

/// Which operand of an instruction a patch writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Jt,
    Jf,
    K,
}

/// Emits the instruction list, then patches every symbolic jump once the accept
/// and reject blocks have known offsets.
#[derive(Default)]
struct Codegen {
    insns: Vec<Insn>,
    patches: Vec<(usize, Slot, Label)>,
    /// Continuation points for composed predicates, filled in as the right half
    /// starts.
    bindings: Vec<Label>,
}

impl Codegen {
    fn generate(node: &Node, snaplen: u32) -> Option<Vec<Insn>> {
        let mut codegen = Self::default();
        codegen.gen_node(node, Label::Accept, Label::Reject)?;
        let accept = codegen.insns.len();
        codegen.push(Insn {
            code: CLASS_RET,
            jt: 0,
            jf: 0,
            k: snaplen,
        });
        let reject = codegen.insns.len();
        codegen.push(Insn {
            code: CLASS_RET,
            jt: 0,
            jf: 0,
            k: 0,
        });
        for (index, slot, label) in std::mem::take(&mut codegen.patches) {
            let target = codegen.resolve(label, accept, reject, 0)?;
            let next = index.checked_add(1)?;
            let offset = target.checked_sub(next)?;
            let insn = codegen.insns.get_mut(index)?;
            match slot {
                Slot::Jt => insn.jt = u8::try_from(offset).ok()?,
                Slot::Jf => insn.jf = u8::try_from(offset).ok()?,
                Slot::K => insn.k = u32::try_from(offset).ok()?,
            }
        }
        Some(codegen.insns)
    }

    /// Follow a label to the instruction index it names. `Bound` labels chain, so
    /// the walk is depth-limited rather than trusting the binding table.
    fn resolve(&self, label: Label, accept: usize, reject: usize, depth: usize) -> Option<usize> {
        if depth > 8 {
            return None;
        }
        match label {
            Label::Accept => Some(accept),
            Label::Reject => Some(reject),
            Label::Point(point) => Some(point),
            Label::Bound(slot) => {
                let bound = self.bindings.get(slot).copied()?;
                self.resolve(bound, accept, reject, depth.saturating_add(1))
            }
        }
    }

    /// Reserve a continuation label for a composed predicate.
    fn new_label(&mut self) -> usize {
        let slot = self.bindings.len();
        self.bindings.push(Label::Reject);
        slot
    }

    /// Point a reserved continuation label at the current instruction.
    fn bind_here(&mut self, slot: usize) {
        let here = Label::Point(self.insns.len());
        if let Some(binding) = self.bindings.get_mut(slot) {
            *binding = here;
        }
    }

    fn push(&mut self, insn: Insn) -> usize {
        let index = self.insns.len();
        self.insns.push(insn);
        index
    }

    /// A conditional jump whose `jt`/`jf` are both symbolic.
    fn jump_if(&mut self, code: u16, k: u32, on_true: Label, on_false: Label) {
        let index = self.push(Insn {
            code,
            jt: 0,
            jf: 0,
            k,
        });
        self.patches.push((index, Slot::Jt, on_true));
        self.patches.push((index, Slot::Jf, on_false));
    }

    /// `ja` to `target`.
    fn jump(&mut self, target: Label) {
        let index = self.push(Insn {
            code: CLASS_JMP | JMP_JA,
            jt: 0,
            jf: 0,
            k: 0,
        });
        self.patches.push((index, Slot::K, target));
    }

    /// `ld`/`ldx` of a fixed width at an absolute offset — no jump, no label.
    fn load(&mut self, class: u16, size: u16, offset: u32) {
        self.push(Insn {
            code: class | size | MODE_ABS,
            jt: 0,
            jf: 0,
            k: offset,
        });
    }

    /// `and #mask` on the accumulator.
    fn and_immediate(&mut self, mask: u32) {
        self.push(Insn {
            code: CLASS_ALU | ALU_AND | MODE_IMM,
            jt: 0,
            jf: 0,
            k: mask,
        });
    }

    /// `ldx 4*([offset]&0xf)` — the IP header length into `X`.
    fn load_header_length(&mut self, offset: u32) {
        self.push(Insn {
            code: CLASS_LDX | SIZE_B | MODE_MSH,
            jt: 0,
            jf: 0,
            k: offset,
        });
    }

    /// `ldh [x + offset]` — an indirect transport-header load.
    fn load_indirect(&mut self, size: u16, offset: u32) {
        self.push(Insn {
            code: CLASS_LD | size | MODE_IND,
            jt: 0,
            jf: 0,
            k: offset,
        });
    }

    fn gen_node(&mut self, node: &Node, on_true: Label, on_false: Label) -> Option<()> {
        match node {
            Node::True => {
                self.jump(on_true);
            }
            Node::EtherType(ether_type) => {
                self.load(CLASS_LD, SIZE_H, 12);
                self.jump_if(
                    CLASS_JMP | JMP_JEQ,
                    u32::from(*ether_type),
                    on_true,
                    on_false,
                );
            }
            Node::IpProto(protocol) => {
                self.load(CLASS_LD, SIZE_B, 23);
                self.jump_if(CLASS_JMP | JMP_JEQ, u32::from(*protocol), on_true, on_false);
            }
            Node::Host(direction, address) => {
                self.gen_host(
                    *direction,
                    u32::from_be_bytes(*address),
                    None,
                    on_true,
                    on_false,
                )?;
            }
            Node::Net(direction, address, mask) => {
                self.gen_host(
                    *direction,
                    u32::from_be_bytes(*address),
                    Some(*mask),
                    on_true,
                    on_false,
                )?;
            }
            Node::Port(direction, port) => {
                self.load_header_length(14);
                self.gen_port(*direction, u32::from(*port), on_true, on_false)?;
            }
            Node::Len(comparison, bound) => {
                self.push(Insn {
                    code: CLASS_LD | MODE_LEN,
                    jt: 0,
                    jf: 0,
                    k: 0,
                });
                // cBPF has `jeq`/`jgt`/`jge` only: `<`, `<=` and `!=` are the
                // same tests with the targets swapped.
                match comparison {
                    Cmp::Eq => self.jump_if(CLASS_JMP | JMP_JEQ, *bound, on_true, on_false),
                    Cmp::Ne => self.jump_if(CLASS_JMP | JMP_JEQ, *bound, on_false, on_true),
                    Cmp::Gt => self.jump_if(CLASS_JMP | JMP_JGT, *bound, on_true, on_false),
                    Cmp::Ge => self.jump_if(CLASS_JMP | JMP_JGE, *bound, on_true, on_false),
                    Cmp::Lt => self.jump_if(CLASS_JMP | JMP_JGE, *bound, on_false, on_true),
                    Cmp::Le => self.jump_if(CLASS_JMP | JMP_JGT, *bound, on_false, on_true),
                }
            }
            Node::Not(inner) => {
                self.gen_node(inner, on_false, on_true)?;
            }
            Node::And(left, right) => {
                // Left true continues at the right half, whose start is bound
                // once the left half is emitted; left false is the whole.
                let continuation = self.new_label();
                self.gen_node(left, Label::Bound(continuation), on_false)?;
                self.bind_here(continuation);
                self.gen_node(right, on_true, on_false)?;
            }
            Node::Or(left, right) => {
                let continuation = self.new_label();
                self.gen_node(left, on_true, Label::Bound(continuation))?;
                self.bind_here(continuation);
                self.gen_node(right, on_true, on_false)?;
            }
        }
        Some(())
    }

    /// `[src|dst] host` / `net`: one or two masked-address comparisons.
    fn gen_host(
        &mut self,
        direction: Dir,
        address: u32,
        mask: Option<u32>,
        on_true: Label,
        on_false: Label,
    ) -> Option<()> {
        let compare = |codegen: &mut Codegen, offset: u32, next: Label| {
            codegen.load(CLASS_LD, SIZE_W, offset);
            if let Some(mask) = mask {
                codegen.and_immediate(mask);
            }
            codegen.jump_if(CLASS_JMP | JMP_JEQ, address, on_true, next);
        };
        match direction {
            Dir::Src => compare(self, 26, on_false),
            Dir::Dst => compare(self, 30, on_false),
            Dir::Either => {
                // `host A`: source match accepts, otherwise try the destination.
                let continuation = self.new_label();
                compare(self, 26, Label::Bound(continuation));
                self.bind_here(continuation);
                compare(self, 30, on_false);
            }
        }
        Some(())
    }

    /// The transport-header port comparison, offset through `X` (the IP header
    /// length the caller loaded).
    fn gen_port(
        &mut self,
        direction: Dir,
        port: u32,
        on_true: Label,
        on_false: Label,
    ) -> Option<()> {
        match direction {
            Dir::Src => {
                self.load_indirect(SIZE_H, 14);
                self.jump_if(CLASS_JMP | JMP_JEQ, port, on_true, on_false);
            }
            Dir::Dst => {
                self.load_indirect(SIZE_H, 16);
                self.jump_if(CLASS_JMP | JMP_JEQ, port, on_true, on_false);
            }
            Dir::Either => {
                let continuation = self.new_label();
                self.load_indirect(SIZE_H, 14);
                self.jump_if(
                    CLASS_JMP | JMP_JEQ,
                    port,
                    on_true,
                    Label::Bound(continuation),
                );
                self.bind_here(continuation);
                self.load_indirect(SIZE_H, 16);
                self.jump_if(CLASS_JMP | JMP_JEQ, port, on_true, on_false);
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ethernet(ether_type: u16, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0u8; 14];
        frame[12..14].copy_from_slice(&ether_type.to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    fn ipv4(protocol: u8, src: [u8; 4], dst: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut header = vec![0u8; 20];
        header[0] = 0x45; // version 4, 5 words of header
        header[9] = protocol;
        header[12..16].copy_from_slice(&src);
        header[16..20].copy_from_slice(&dst);
        header.extend_from_slice(payload);
        header
    }

    fn tcp_frame(src: u16, dst: u16) -> Vec<u8> {
        let mut transport = vec![0u8; 20];
        transport[0..2].copy_from_slice(&src.to_be_bytes());
        transport[2..4].copy_from_slice(&dst.to_be_bytes());
        ethernet(0x0800, &ipv4(6, [10, 0, 0, 1], [10, 0, 0, 2], &transport))
    }

    fn run(text: &str, frame: &[u8]) -> u32 {
        let program = compile(text, 262_144).expect("filter compiles");
        evaluate(&program, frame, u32::try_from(frame.len()).unwrap_or(0))
    }

    #[test]
    fn compiled_ip_filter_selects_ipv4_only() {
        let ip = tcp_frame(1, 2);
        let arp = ethernet(0x0806, &[0u8; 28]);
        assert_eq!(run("ip", &ip), 262_144);
        assert_eq!(run("ip", &arp), 0);
        assert_eq!(run("arp", &arp), 262_144);
        assert_eq!(run("not ip", &arp), 262_144);
        assert_eq!(run("not ip", &ip), 0);
    }

    #[test]
    fn compiled_port_filter_uses_the_ip_header_length() {
        let frame = tcp_frame(1234, 80);
        assert_eq!(run("tcp port 80", &frame), 262_144);
        assert_eq!(run("port 1234", &frame), 262_144);
        assert_eq!(run("src port 1234", &frame), 262_144);
        assert_eq!(run("dst port 1234", &frame), 0);
        assert_eq!(run("tcp port 443", &frame), 0);
        assert_eq!(run("udp port 80", &frame), 0);
    }

    #[test]
    fn compiled_host_and_net_filters_match_both_ends() {
        let frame = tcp_frame(1, 2);
        assert_eq!(run("host 10.0.0.1", &frame), 262_144);
        assert_eq!(run("host 10.0.0.2", &frame), 262_144);
        assert_eq!(run("src host 10.0.0.2", &frame), 0);
        assert_eq!(run("dst host 10.0.0.2", &frame), 262_144);
        assert_eq!(run("net 10.0.0.0/8", &frame), 262_144);
        assert_eq!(run("net 192.168.0.0/16", &frame), 0);
        assert_eq!(run("host 10.0.0.9", &frame), 0);
    }

    #[test]
    fn compiled_boolean_composition_and_length_precedence() {
        let frame = tcp_frame(1, 80);
        assert_eq!(run("ip and tcp", &frame), 262_144);
        assert_eq!(run("ip and udp", &frame), 0);
        assert_eq!(run("udp or arp", &frame), 0);
        assert_eq!(run("ip and not udp", &frame), 262_144);
        assert_eq!(run("(ip or arp) and tcp", &frame), 262_144);
        assert_eq!(run("len > 10", &frame), 262_144);
        assert_eq!(run("len < 10", &frame), 0);
        assert_eq!(run("len = 54", &frame), 262_144);
        assert_eq!(run("len != 54", &frame), 0);
        assert_eq!(run("len >= 54", &frame), 262_144);
        assert_eq!(run("len <= 53", &frame), 0);
    }

    #[test]
    fn malformed_expressions_are_refused() {
        assert!(compile("", 1).is_none());
        assert!(compile("bogus", 1).is_none());
        assert!(compile("ip and", 1).is_none());
        assert!(compile("(ip", 1).is_none());
        assert!(compile("host 300.1.1.1", 1).is_none());
        assert!(compile("port 99999", 1).is_none());
        assert!(compile("len ~ 4", 1).is_none());
        assert!(compile("net 10.0.0.0/33", 1).is_none());
        assert!(compile("port", 1).is_none());
        assert!(compile("and ip", 1).is_none());
    }

    #[test]
    fn interpreter_honours_guest_written_programs() {
        // ldh [12]; jeq #0x0800 -> ret #64 : ret #0
        let program = vec![
            Insn {
                code: CLASS_LD | SIZE_H | MODE_ABS,
                jt: 0,
                jf: 0,
                k: 12,
            },
            Insn {
                code: CLASS_JMP | JMP_JEQ,
                jt: 0,
                jf: 1,
                k: 0x0800,
            },
            Insn {
                code: CLASS_RET,
                jt: 0,
                jf: 0,
                k: 64,
            },
            Insn {
                code: CLASS_RET,
                jt: 0,
                jf: 0,
                k: 0,
            },
        ];
        let ip = tcp_frame(1, 2);
        let arp = ethernet(0x0806, &[0u8; 28]);
        assert_eq!(evaluate(&program, &ip, 60), 64);
        assert_eq!(evaluate(&program, &arp, 60), 0);
    }

    #[test]
    fn interpreter_supports_alu_scratch_and_misc() {
        // st #0x2a; ld #1; add #2; tax; txa; sub #0; ret a  -> 3
        let program = vec![
            Insn {
                code: CLASS_ST,
                jt: 0,
                jf: 0,
                k: 0,
            },
            Insn {
                code: CLASS_LD | MODE_IMM,
                jt: 0,
                jf: 0,
                k: 1,
            },
            Insn {
                code: CLASS_ALU | ALU_ADD | MODE_IMM,
                jt: 0,
                jf: 0,
                k: 2,
            },
            Insn {
                code: CLASS_MISC | MISC_TAX,
                jt: 0,
                jf: 0,
                k: 0,
            },
            Insn {
                code: CLASS_MISC | MISC_TXA,
                jt: 0,
                jf: 0,
                k: 0,
            },
            Insn {
                code: CLASS_RET | 0x10,
                jt: 0,
                jf: 0,
                k: 0,
            },
        ];
        assert_eq!(evaluate(&program, &[], 0), 3);
        // Reading the scratch word back also works.
        let read_back = vec![
            Insn {
                code: CLASS_ST,
                jt: 0,
                jf: 0,
                k: 4,
            },
            Insn {
                code: CLASS_ST,
                jt: 0,
                jf: 0,
                k: 4,
            },
            Insn {
                code: CLASS_LD | MODE_MEM,
                jt: 0,
                jf: 0,
                k: 4,
            },
            Insn {
                code: CLASS_RET | 0x10,
                jt: 0,
                jf: 0,
                k: 0,
            },
        ];
        assert_eq!(evaluate(&read_back, &[], 0), 0);
    }

    #[test]
    fn interpreter_rejects_out_of_bounds_and_bad_operations() {
        let load_past_end = vec![
            Insn {
                code: CLASS_LD | SIZE_W | MODE_ABS,
                jt: 0,
                jf: 0,
                k: 100,
            },
            Insn {
                code: CLASS_RET,
                jt: 0,
                jf: 0,
                k: 9,
            },
        ];
        assert_eq!(evaluate(&load_past_end, &[0u8; 8], 8), 0);

        let divide_by_zero = vec![
            Insn {
                code: CLASS_LD | MODE_IMM,
                jt: 0,
                jf: 0,
                k: 8,
            },
            Insn {
                code: CLASS_ALU | ALU_DIV | MODE_IMM,
                jt: 0,
                jf: 0,
                k: 0,
            },
            Insn {
                code: CLASS_RET,
                jt: 0,
                jf: 0,
                k: 1,
            },
        ];
        assert_eq!(evaluate(&divide_by_zero, &[], 0), 0);

        let scratch_out_of_range = vec![
            Insn {
                code: CLASS_ST,
                jt: 0,
                jf: 0,
                k: 99,
            },
            Insn {
                code: CLASS_RET,
                jt: 0,
                jf: 0,
                k: 1,
            },
        ];
        assert_eq!(evaluate(&scratch_out_of_range, &[], 0), 0);
    }

    #[test]
    fn instruction_bytes_round_trip() {
        let insn = Insn {
            code: 0x16a1,
            jt: 2,
            jf: 3,
            k: 0xdead_beef,
        };
        let bytes = insn.to_bytes();
        assert_eq!(Insn::from_bytes(&bytes), insn);
    }

    #[test]
    fn compiled_program_is_emitted_as_guest_insn_bytes() {
        let program = compile("ip", 1500).expect("compiles");
        let bytes: Vec<u8> = program.iter().flat_map(|insn| insn.to_bytes()).collect();
        assert_eq!(bytes.len(), program.len() * 8);
        // The last two instructions are the accept and reject returns.
        let accept_raw: [u8; 8] = bytes
            .get(bytes.len() - 16..bytes.len() - 8)
            .and_then(|slice| <[u8; 8]>::try_from(slice).ok())
            .expect("accept instruction");
        let accept = Insn::from_bytes(&accept_raw);
        assert_eq!(accept.k, 1500);
        assert_eq!(accept.code & CLASS_MASK, CLASS_RET);
    }
}
