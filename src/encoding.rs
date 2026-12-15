//! Detection and decoding of legacy 8-bit encodings of text files.

/// Encodings the reader recognises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Windows1251,
    Koi8R,
    Cp1252,
    /// Never detected; selected by an XML declaration.
    Iso8859_1,
}

/// Guesses the encoding of a text from its first bytes. Returns the encoding and the number of
/// bytes of a byte order mark to skip.
///
/// Valid UTF-8 wins. Otherwise Cyrillic encodings are told apart by letter case: natural text is
/// mostly lower case, which is 0xE0..0xFF in Windows-1251 and 0xC0..0xDF in KOI8-R. Only text
/// whose high bytes all lie below 0xC0 is taken as Windows-1252, so accented Western text is
/// read as Cyrillic; this is the behaviour of the C++ firmware.
pub fn detect_encoding(data: &[u8]) -> (Encoding, usize) {
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return (Encoding::Utf8, 3);
    }

    let mut has_high_bytes = false;
    let mut valid_utf8 = true;
    let mut i = 0;
    while i < data.len() {
        let byte = data[i];
        if byte < 0x80 {
            i += 1;
            continue;
        }
        has_high_bytes = true;
        let expected = match byte {
            0xC2..=0xDF => 1,
            0xE0..=0xEF => 2,
            0xF0..=0xF4 => 3,
            _ => {
                valid_utf8 = false;
                break;
            }
        };
        // A sequence cut off by the end of the sample is not an error.
        if i + expected >= data.len() {
            break;
        }
        if data[i + 1..=i + expected].iter().any(|byte| byte & 0xC0 != 0x80) {
            valid_utf8 = false;
            break;
        }
        i += 1 + expected;
    }
    if valid_utf8 {
        return (Encoding::Utf8, 0);
    }

    let lower_1251 = data.iter().filter(|byte| **byte >= 0xE0).count();
    let lower_koi8 = data.iter().filter(|byte| (0xC0..0xE0).contains(*byte)).count();
    let encoding = if lower_1251 + lower_koi8 > 0 {
        if lower_1251 > lower_koi8 { Encoding::Windows1251 } else { Encoding::Koi8R }
    } else if has_high_bytes {
        Encoding::Cp1252
    } else {
        Encoding::Utf8
    };
    (encoding, 0)
}

#[rustfmt::skip]
const WINDOWS_1251: [u16; 128] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409, 0x2039, 0x040A, 0x040C, 0x040B, 0x040F,
    0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0,      0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F,
    0x00A0, 0x040E, 0x045E, 0x0408, 0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9, 0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407,
    0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7, 0x0451, 0x2116, 0x0454, 0x00BB, 0x0458, 0x0405, 0x0455, 0x0457,
    0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417, 0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E, 0x041F,
    0x0420, 0x0421, 0x0422, 0x0423, 0x0424, 0x0425, 0x0426, 0x0427, 0x0428, 0x0429, 0x042A, 0x042B, 0x042C, 0x042D, 0x042E, 0x042F,
    0x0430, 0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437, 0x0438, 0x0439, 0x043A, 0x043B, 0x043C, 0x043D, 0x043E, 0x043F,
    0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447, 0x0448, 0x0449, 0x044A, 0x044B, 0x044C, 0x044D, 0x044E, 0x044F,
];

#[rustfmt::skip]
const KOI8_R: [u16; 128] = [
    0x2500, 0x2502, 0x250C, 0x2510, 0x2514, 0x2518, 0x251C, 0x2524, 0x252C, 0x2534, 0x253C, 0x2580, 0x2584, 0x2588, 0x258C, 0x2590,
    0x2591, 0x2592, 0x2593, 0x2320, 0x25A0, 0x2219, 0x221A, 0x2248, 0x2264, 0x2265, 0x00A0, 0x2321, 0x00B0, 0x00B2, 0x00B7, 0x00F7,
    0x2550, 0x2551, 0x2552, 0x0451, 0x2553, 0x2554, 0x2555, 0x2556, 0x2557, 0x2558, 0x2559, 0x255A, 0x255B, 0x255C, 0x255D, 0x255E,
    0x255F, 0x2560, 0x2561, 0x0401, 0x2562, 0x2563, 0x2564, 0x2565, 0x2566, 0x2567, 0x2568, 0x2569, 0x256A, 0x256B, 0x256C, 0x00A9,
    0x044E, 0x0430, 0x0431, 0x0446, 0x0434, 0x0435, 0x0444, 0x0433, 0x0445, 0x0438, 0x0439, 0x043A, 0x043B, 0x043C, 0x043D, 0x043E,
    0x043F, 0x044F, 0x0440, 0x0441, 0x0442, 0x0443, 0x0436, 0x0432, 0x044C, 0x044B, 0x0437, 0x0448, 0x044D, 0x0449, 0x0447, 0x044A,
    0x042E, 0x0410, 0x0411, 0x0426, 0x0414, 0x0415, 0x0424, 0x0413, 0x0425, 0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E,
    0x041F, 0x042F, 0x0420, 0x0421, 0x0422, 0x0423, 0x0416, 0x0412, 0x042C, 0x042B, 0x0417, 0x0428, 0x042D, 0x0429, 0x0427, 0x042A,
];

/// Windows-1252 differs from ISO-8859-1 only in 0x80..0x9F.
#[rustfmt::skip]
const CP1252_LOW: [u16; 32] = [
    0x20AC, 0,      0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0,      0x017D, 0,
    0,      0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0,      0x017E, 0x0178,
];

impl Encoding {
    /// The encoding for a name from an XML declaration or a charset attribute.
    pub fn from_label(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => Some(Encoding::Utf8),
            "windows-1251" | "cp1251" | "cp-1251" | "win-1251" => Some(Encoding::Windows1251),
            "koi8-r" | "koi8r" => Some(Encoding::Koi8R),
            "windows-1252" | "cp1252" => Some(Encoding::Cp1252),
            "iso-8859-1" | "latin1" | "latin-1" => Some(Encoding::Iso8859_1),
            _ => None,
        }
    }

    /// Decodes a byte of 0x80 or above to a character; `None` for UTF-8, where bytes pass
    /// through, and for bytes the encoding does not define.
    pub fn decode_high(self, byte: u8) -> Option<char> {
        let index = usize::from(byte.checked_sub(0x80)?);
        let cp = match self {
            Encoding::Utf8 => return None,
            Encoding::Windows1251 => WINDOWS_1251[index],
            Encoding::Koi8R => KOI8_R[index],
            Encoding::Cp1252 if index < 32 => CP1252_LOW[index],
            Encoding::Cp1252 | Encoding::Iso8859_1 => u16::from(byte),
        };
        char::from_u32(u32::from(cp)).filter(|ch| *ch != '\0')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_utf8_and_bom() {
        assert_eq!(detect_encoding("Привет".as_bytes()), (Encoding::Utf8, 0));
        assert_eq!(detect_encoding(b"\xEF\xBB\xBFtext"), (Encoding::Utf8, 3));
        assert_eq!(detect_encoding(b"plain"), (Encoding::Utf8, 0));
        // A multi-byte sequence cut by the end of the sample is still UTF-8.
        assert_eq!(detect_encoding(&"Привет".as_bytes()[..5]), (Encoding::Utf8, 0));
    }

    #[test]
    fn tells_cyrillic_encodings_apart() {
        // "Лорем, ипсум" in both encodings.
        let cp1251 = b"\xCB\xEE\xF0\xE5\xEC, \xE8\xEF\xF1\xF3\xEC";
        let koi8 = b"\xEC\xCF\xD2\xC5\xCD, \xC9\xD0\xD3\xD5\xCD";
        assert_eq!(detect_encoding(cp1251).0, Encoding::Windows1251);
        assert_eq!(detect_encoding(koi8).0, Encoding::Koi8R);
        let decode = |bytes: &[u8], encoding: Encoding| -> String {
            bytes.iter().map(|byte| encoding.decode_high(*byte).unwrap_or(char::from(*byte))).collect()
        };
        assert_eq!(decode(cp1251, Encoding::Windows1251), "Лорем, ипсум");
        assert_eq!(decode(koi8, Encoding::Koi8R), "Лорем, ипсум");
    }

    #[test]
    fn only_punctuation_bytes_give_cp1252() {
        assert_eq!(detect_encoding(b"\x93quoted\x94").0, Encoding::Cp1252);
        // An accented letter is in the Cyrillic byte range and wins.
        assert_eq!(detect_encoding(b"caf\xE9 \x93quoted\x94").0, Encoding::Windows1251);
        assert_eq!(Encoding::Cp1252.decode_high(0xE9), Some('é'));
        assert_eq!(Encoding::Cp1252.decode_high(0x93), Some('“'));
        assert_eq!(Encoding::Cp1252.decode_high(0x81), None);
        assert_eq!(Encoding::Utf8.decode_high(0xE9), None);
    }
}
