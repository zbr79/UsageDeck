//! How wide text is, without asking the system: the advance widths of Segoe UI. The layout needs
//! them to place text beside text and to know when something has to wrap, and stays testable.

/// In 1/2048 of the font size, from the space on.
#[rustfmt::skip]
const REGULAR: [u16; 95] = [
    561, 582, 803, 1210, 1104, 1676, 1639, 471, 618, 618, 854, 1401, 444, 819, 444, 798, 1104,
    1104, 1104, 1104, 1104, 1104, 1104, 1104, 1104, 1104, 444, 444, 1401, 1401, 1401, 918, 1956,
    1321, 1174, 1268, 1436, 1036, 1000, 1405, 1454, 545, 731, 1188, 964, 1839, 1532, 1544, 1147,
    1544, 1225, 1088, 1073, 1407, 1272, 1913, 1208, 1132, 1168, 618, 776, 618, 1401, 850, 549,
    1042, 1204, 946, 1206, 1071, 641, 1206, 1159, 496, 496, 1018, 496, 1764, 1159, 1200, 1204,
    1206, 712, 869, 694, 1159, 981, 1480, 940, 991, 926, 618, 490, 618, 1401,
];
#[rustfmt::skip]
const SEMI_BOLD: [u16; 95] = [
    564, 641, 941, 1212, 1153, 1743, 1706, 557, 710, 710, 906, 1432, 518, 825, 518, 871, 1153,
    1153, 1153, 1153, 1153, 1153, 1153, 1153, 1153, 1153, 518, 518, 1432, 1432, 1432, 904, 1955,
    1400, 1267, 1275, 1485, 1072, 1043, 1439, 1531, 614, 852, 1282, 1019, 1920, 1589, 1550, 1221,
    1550, 1300, 1128, 1158, 1456, 1335, 2010, 1297, 1206, 1218, 710, 854, 710, 1432, 850, 612,
    1082, 1248, 971, 1247, 1096, 737, 1247, 1208, 553, 553, 1103, 553, 1839, 1212, 1235, 1248,
    1247, 781, 890, 763, 1212, 1067, 1582, 1067, 1065, 963, 710, 609, 710, 1432,
];

fn char_width(c: char, bold: bool) -> f32 {
    let table = if bold { &SEMI_BOLD } else { &REGULAR };
    let units = match (c as usize).checked_sub(32).and_then(|i| table.get(i)) {
        Some(w) => *w,
        None => match c {
            '·' => 518,
            '’' => 552,
            '…' => 1746,
            // Wide enough for accented letters; Asian ones fill a square.
            '\u{a0}'..='\u{2fff}' => 1300,
            _ => 2048,
        },
    };
    f32::from(units) / 2048.0
}

pub fn text_width(text: &str, size: f32, bold: bool) -> f32 {
    text.chars().map(|c| char_width(c, bold)).sum::<f32>() * size
}

/// How many lines `text` needs at this width when it wraps between words.
pub fn line_count(text: &str, size: f32, bold: bool, width: f32) -> usize {
    let space = char_width(' ', bold) * size;
    let mut lines = 1;
    let mut used = 0.0;
    for word in text.split_whitespace() {
        let w = text_width(word, size, bold);
        if used > 0.0 && used + space + w > width {
            lines += 1;
            used = 0.0;
        }
        used += w + if used > 0.0 { space } else { 0.0 };
        while used > width && width > size * 2.0 {
            lines += 1;
            used -= width;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_have_one_width_so_columns_of_numbers_line_up() {
        for bold in [false, true] {
            let one = text_width("1", 14.0, bold);
            assert!(('0'..='9').all(|c| text_width(&c.to_string(), 14.0, bold) == one));
        }
        assert!((text_width("$139.92", 14.0, false) - 48.3).abs() < 0.5);
        assert_eq!(text_width("", 14.0, false), 0.0);
    }

    #[test]
    fn wrapping_counts_lines() {
        assert_eq!(line_count("", 12.0, false, 100.0), 1);
        assert_eq!(line_count("one two", 12.0, false, 100.0), 1);
        assert_eq!(line_count("one two", 12.0, false, 30.0), 2);
        assert_eq!(line_count("averyveryverylongword", 12.0, false, 60.0), 3);
    }
}
