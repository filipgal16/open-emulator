//! Writes AML, the byte code in which ACPI tables describe devices. Only the words this machine needs.
//!
//! The encodings are those of the ACPI specification 6.5, chapter 20.

/// A name of up to four letters, filled up with underscores.
fn segment(name: &str) -> [u8; 4] {
    assert!(name.len() <= 4 && name.is_ascii(), "{name:?} is no AML name");
    let mut segment = *b"____";
    segment[..name.len()].copy_from_slice(name.as_bytes());
    segment
}

/// Puts the length in front of a body. The length counts itself.
fn package(body: &[u8]) -> Vec<u8> {
    let length = |bytes: usize| body.len() + bytes;
    let mut out = match body.len() {
        0..=0x3E => vec![length(1) as u8],
        0x3F..=0xFFD => vec![0x40 | (length(2) & 0xF) as u8, (length(2) >> 4) as u8],
        _ => {
            assert!(length(3) < 1 << 20, "too long for a package of three length bytes");
            vec![0x80 | (length(3) & 0xF) as u8, (length(3) >> 4) as u8, (length(3) >> 12) as u8]
        }
    };
    out.extend_from_slice(body);
    out
}

pub fn integer(value: u64) -> Vec<u8> {
    match value {
        0 | 1 => vec![value as u8],
        2..=0xFF => vec![0x0A, value as u8],
        0x100..=0xFFFF => [&[0x0B][..], &(value as u16).to_le_bytes()].concat(),
        0x1_0000..=0xFFFF_FFFF => [&[0x0C][..], &(value as u32).to_le_bytes()].concat(),
        _ => [&[0x0E][..], &value.to_le_bytes()].concat(),
    }
}

/// The short form of a device name such as "PNP0501".
pub fn eisa_id(id: &str) -> Vec<u8> {
    let bytes = id.as_bytes();
    let letter = |at: usize| u32::from(bytes[at] - b'A' + 1);
    let number = u32::from_str_radix(&id[3..], 16).expect("four hexadecimal digits");
    let packed = letter(0) << 26 | letter(1) << 21 | letter(2) << 16 | number;
    // The number is stored with its most significant byte first.
    [&[0x0C][..], &packed.to_be_bytes()].concat()
}

pub fn string(text: &str) -> Vec<u8> {
    [&[0x0D][..], text.as_bytes(), &[0]].concat()
}

/// `Name (name, value)`
pub fn name(name: &str, value: &[u8]) -> Vec<u8> {
    [&[0x08][..], &segment(name), value].concat()
}

/// `Scope (\name) { content }`
pub fn scope(name: &str, content: &[u8]) -> Vec<u8> {
    [&[0x10][..], &package(&[&[b'\\'][..], &segment(name), content].concat())].concat()
}

/// `Device (name) { content }`
pub fn device(name: &str, content: &[u8]) -> Vec<u8> {
    [&[0x5B, 0x82][..], &package(&[&segment(name)[..], content].concat())].concat()
}

/// `Package () { elements }`
pub fn list(elements: &[Vec<u8>]) -> Vec<u8> {
    [&[0x12][..], &package(&[&[elements.len() as u8][..], &elements.concat()].concat())].concat()
}

/// `ResourceTemplate () { resources }`: what a device uses.
pub fn resources(resources: &[Vec<u8>]) -> Vec<u8> {
    let mut content = resources.concat();
    // The end mark. A checksum of zero means "not checked".
    content.extend([0x79, 0]);
    [&[0x11][..], &package(&[integer(content.len() as u64), content].concat())].concat()
}

/// A range of ports at a fixed place.
pub fn ports(start: u16, count: u8) -> Vec<u8> {
    let [low, high] = start.to_le_bytes();
    vec![0x47, 1, low, high, low, high, 1, count]
}

/// The numbers of the buses behind a bridge: only bus 0.
pub fn bus_zero() -> Vec<u8> {
    const BUSES: u8 = 2;
    window(0x88, BUSES, 0, [0, 0, 0, 0, 1].map(u16::to_le_bytes).concat())
}

/// A range of addresses that a bridge hands on to the devices behind it.
pub fn memory_window(start: u64, size: u64) -> Vec<u8> {
    const MEMORY: u8 = 0;
    const WRITABLE: u8 = 1;
    window(0x8A, MEMORY, WRITABLE, [0, start, start + (size - 1), 0, size].map(u64::to_le_bytes).concat())
}

/// The addresses at which a device has its registers.
pub fn registers(start: u32, size: u32) -> Vec<u8> {
    const WRITABLE: u8 = 1;
    [&[0x86, 9, 0, WRITABLE][..], &start.to_le_bytes(), &size.to_le_bytes()].concat()
}

/// A range with fixed ends. The numbers are its granularity, first, last, offset and length.
fn window(tag: u8, kind: u8, kind_flags: u8, numbers: Vec<u8>) -> Vec<u8> {
    const FIXED_START: u8 = 1 << 2;
    const FIXED_END: u8 = 1 << 3;
    let head = [kind, FIXED_START | FIXED_END, kind_flags];
    [&[tag][..], &((head.len() + numbers.len()) as u16).to_le_bytes(), &head, &numbers].concat()
}

/// How an interrupt comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// As a short pulse.
    Pulse,
    /// It lasts until the device has been served.
    Level,
}

pub fn interrupt(number: u32, signal: Signal) -> Vec<u8> {
    const CONSUMER: u8 = 1;
    let signal = if signal == Signal::Pulse { 1 << 1 } else { 0 };
    [&[0x89, 6, 0, CONSUMER | signal, 1][..], &number.to_le_bytes()].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_count_themselves() {
        assert_eq!(package(&[]), [1]);
        assert_eq!(package(&[7; 0x3E])[0], 0x3F);
        assert_eq!(package(&[7; 0x3F])[..2], [0x41, 0x04], "0x41 bytes: 0x3F and the two of the length");
        assert_eq!(package(&[7; 0x1000])[..3], [0x83, 0x00, 0x01], "0x1003 bytes");
    }

    #[test]
    fn matches_what_the_reference_compiler_writes() {
        assert_eq!(eisa_id("PNP0501"), [0x0C, 0x41, 0xD0, 0x05, 0x01]);
        assert_eq!(integer(0x3F8), [0x0B, 0xF8, 0x03]);
        // WordBusNumber (, MinFixed, MaxFixed, , 0, 0, 0, 0, 1), as iasl writes it
        assert_eq!(bus_zero(), [0x88, 0x0D, 0, 2, 0x0C, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        // Memory32Fixed (ReadWrite, 0xFEC10000, 0x2000)
        assert_eq!(registers(0xFEC1_0000, 0x2000), [0x86, 9, 0, 1, 0, 0, 0xC1, 0xFE, 0, 0x20, 0, 0]);
        // QWordMemory (, , MinFixed, MaxFixed, , ReadWrite, 0, 0x400000000, 0x7FFFFFFFF, 0, 0x400000000)
        let window = memory_window(16 << 30, 16 << 30);
        assert_eq!((window.len(), &window[..6], window[18], window[22..30].to_vec()), (46, &[0x8A, 0x2B, 0, 0, 0x0C, 1][..], 4, 0x7_FFFF_FFFFu64.to_le_bytes().to_vec()));
        // Name (_S5, Package () { 5 })
        assert_eq!(name("_S5", &list(&[integer(5)])), [0x08, b'_', b'S', b'5', b'_', 0x12, 4, 1, 0x0A, 5]);
        // Scope (\_SB) { Device (COM1) {} }
        let com = scope("_SB", &device("COM1", &[]));
        assert_eq!(com, [0x10, 0x0D, b'\\', b'_', b'S', b'B', b'_', 0x5B, 0x82, 5, b'C', b'O', b'M', b'1']);
    }
}
