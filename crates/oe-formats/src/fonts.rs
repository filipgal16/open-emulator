//! Inter, the typeface of open-emulator, built in once for the app's window and for our ROMs.
//!
//! The app draws its window with these three weights, and the ROM builder writes the same bytes
//! into an image, so the shell and Android read as one product and the app carries one copy.
//! They are the static instances Google Fonts serves of Inter 4.001, under the SIL Open Font
//! License 1.1, which goes wherever they go ([`OFL`]).
//!
//! Whatever is here can end up in a ROM, so every file is pinned by its SHA-256 in the tests
//! below: replacing one is a deliberate change made together with its pin, and it rebuilds the
//! ROMs that use it, because `recipe_hash` covers the content.

/// One weight of Inter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Inter {
    Regular,
    Medium,
    SemiBold,
}

impl Inter {
    pub const ALL: [Inter; 3] = [Inter::Regular, Inter::Medium, Inter::SemiBold];

    /// The weight on the CSS and Android scale, as the font's own OS/2 table gives it.
    pub fn weight(self) -> u16 {
        match self {
            Inter::Regular => 400,
            Inter::Medium => 500,
            Inter::SemiBold => 600,
        }
    }

    /// The file's name, in the repository and in a ROM.
    pub fn file_name(self) -> &'static str {
        match self {
            Inter::Regular => "Inter-Regular.ttf",
            Inter::Medium => "Inter-Medium.ttf",
            Inter::SemiBold => "Inter-SemiBold.ttf",
        }
    }

    /// The font file.
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Inter::Regular => REGULAR,
            Inter::Medium => MEDIUM,
            Inter::SemiBold => SEMIBOLD,
        }
    }
}

// Statics rather than consts, so the binary holds one copy whichever crate reads them.
static REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
static MEDIUM: &[u8] = include_bytes!("../assets/fonts/Inter-Medium.ttf");
static SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");

/// The SIL Open Font License 1.1 under Inter's copyright line. Checked out with LF line endings
/// everywhere (`.gitattributes`), so a ROM gets the same bytes whichever machine builds it.
pub static OFL: &str = include_str!("../assets/fonts/OFL.txt");

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::bytes::hex;

    #[test]
    fn every_file_is_the_one_pinned_here() {
        let pins = [
            (Inter::Regular, "1b08e7fc267a5c7e1d614100f604b83e7e8a0be241f0f288faa2b3ac93a683ba"),
            (Inter::Medium, "8c883f63b2c4157d997319f2c8bc6995ed4357ef371940d31ca159004a4aae63"),
            (Inter::SemiBold, "e7a1aaf7eda9f2fad4131725fa556265ec75ca7b2d756260173a040363e8d4f7"),
        ];
        assert_eq!(pins.map(|(face, _)| face), Inter::ALL, "one pin per weight");
        for (face, pin) in pins {
            assert_eq!(hex(&Sha256::digest(face.bytes())), pin, "{}", face.file_name());
        }
        assert_eq!(
            hex(&Sha256::digest(OFL.as_bytes())),
            "bdfd78b63f1bea5901b3e4eb63e154a4542136914ef6ecee542507485d7ed83a",
            "OFL.txt, which has to have LF line endings"
        );
    }

    /// A font list will claim these weights for these files, so each file has to be what it says.
    #[test]
    fn every_file_is_a_truetype_font_of_its_weight() {
        for face in Inter::ALL {
            let font = face.bytes();
            assert_eq!(font[..4], [0, 1, 0, 0], "{} is not TrueType", face.file_name());
            assert_eq!(os2_weight(font), Some(face.weight()), "{}", face.file_name());
        }
    }

    /// `usWeightClass` from the OS/2 table, found through the table directory.
    fn os2_weight(font: &[u8]) -> Option<u16> {
        let be16 = |at: usize| font.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]));
        let be32 = |at: usize| font.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        for record in (0..usize::from(be16(4)?)).map(|i| 12 + 16 * i) {
            if font.get(record..record + 4)? == b"OS/2" {
                return be16(usize::try_from(be32(record + 8)?).ok()? + 4);
            }
        }
        None
    }
}
