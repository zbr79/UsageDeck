//! Numbers as the Usage page writes them, and the steps of its axis.

use usagedeck_core::usage::report::Metric;

fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// "2,914"
pub fn count(n: u64) -> String {
    grouped(n)
}

/// "1 reply", "2,914 replies"
pub fn counted(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", grouped(n), if n == 1 { one } else { many })
}

/// "$341.28", "$12,345.67". An amount too small for a cent is never written as nothing.
pub fn money(v: f64) -> String {
    if !v.is_finite() || v <= 0.0 {
        return "$0.00".to_string();
    }
    if v < 0.005 {
        return "<$0.01".to_string();
    }
    let cents = (v * 100.0).round() as u64;
    format!("${}.{:02}", grouped(cents / 100), cents % 100)
}

/// "$26.85", from a thousand up without cents: "$1,204".
pub fn money_short(v: f64) -> String {
    if v.is_finite() && v >= 999.995 {
        format!("${}", grouped(v.round() as u64))
    } else {
        money(v)
    }
}

/// "950", "12.3K", "0.9M", "418M", "1.2B"
pub fn tokens(n: u64) -> String {
    let scaled = |unit: f64, name: &str| {
        let v = n as f64 / unit;
        if v < 99.95 {
            let text = format!("{v:.1}");
            format!("{}{name}", text.strip_suffix(".0").unwrap_or(&text))
        } else {
            format!("{}{name}", grouped(v.round() as u64))
        }
    };
    match n {
        0..1_000 => n.to_string(),
        1_000..99_950 => scaled(1e3, "K"),
        99_950..999_500_000 => scaled(1e6, "M"),
        _ => scaled(1e9, "B"),
    }
}

pub fn value(metric: Metric, v: f64) -> String {
    match metric {
        Metric::Cost => money(v),
        Metric::Tokens => tokens(v.max(0.0) as u64),
    }
}

/// "24%", "<1%"; empty when there is nothing to compare with.
pub fn share(part: f64, whole: f64) -> String {
    if whole <= 0.0 || part <= 0.0 {
        return String::new();
    }
    percent(part / whole * 100.0)
}

/// "46%", "<1%"
pub fn percent(pct: f64) -> String {
    if pct > 0.0 && pct < 0.5 {
        return "<1%".to_string();
    }
    format!("{}%", grouped(pct.max(0.0).round() as u64))
}

/// The lines of an axis from 0 to its top, the last one: at most five, evenly spaced on round
/// numbers, with the top at or above `max`. Only 0 when there is nothing to show.
pub fn axis(max: f64, metric: Metric) -> Vec<f64> {
    if !max.is_finite() || max <= 0.0 {
        return vec![0.0];
    }
    let smallest = match metric {
        Metric::Cost => 0.01,
        Metric::Tokens => 1.0,
    };
    let mut unit = 10f64.powf((max / 4.0).log10().floor()).max(smallest);
    loop {
        for factor in [1.0, 2.0, 2.5, 5.0] {
            let step = unit * factor;
            let whole = metric == Metric::Cost || step.fract() == 0.0;
            // A hair of room, so that 30.000000000000004 does not ask for a fourth line.
            let lines = (max / step - 1e-9).ceil().max(1.0);
            if whole && lines <= 4.0 {
                return (0..=lines as u32).map(|i| step * f64::from(i)).collect();
            }
        }
        unit *= 10.0;
    }
}

/// An axis label: "$30", "$0.25", "$1,500", "50M".
pub fn axis_label(v: f64, metric: Metric) -> String {
    match metric {
        Metric::Tokens => tokens(v.round() as u64),
        Metric::Cost if (v - v.round()).abs() < 1e-6 => format!("${}", grouped(v.round() as u64)),
        Metric::Cost => money(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_money() {
        for (v, long, short) in [
            (0.0, "$0.00", "$0.00"),
            (0.001, "<$0.01", "<$0.01"),
            (0.005, "$0.01", "$0.01"),
            (26.846, "$26.85", "$26.85"),
            (999.99, "$999.99", "$999.99"),
            (999.999, "$1,000.00", "$1,000"),
            (1_203.6, "$1,203.60", "$1,204"),
            (12_345.67, "$12,345.67", "$12,346"),
            (1_234_567.0, "$1,234,567.00", "$1,234,567"),
            (-3.0, "$0.00", "$0.00"),
            (f64::NAN, "$0.00", "$0.00"),
        ] {
            assert_eq!(money(v), long, "{v}");
            assert_eq!(money_short(v), short, "{v}");
        }
    }

    #[test]
    fn writes_tokens_and_counts() {
        for (n, text) in [
            (0, "0"),
            (950, "950"),
            (999, "999"),
            (1_000, "1K"),
            (12_345, "12.3K"),
            (99_949, "99.9K"),
            (99_950, "0.1M"),
            (900_000, "0.9M"),
            (31_240_000, "31.2M"),
            (24_000_000, "24M"),
            (99_949_000, "99.9M"),
            (99_960_000, "100M"),
            (418_400_000, "418M"),
            (999_400_000, "999M"),
            (999_600_000, "1B"),
            (1_234_000_000, "1.2B"),
            (1_234_000_000_000, "1,234B"),
        ] {
            assert_eq!(tokens(n), text, "{n}");
        }
        assert_eq!(count(2_914), "2,914");
        assert_eq!(count(7), "7");
        assert_eq!(counted(1, "reply", "replies"), "1 reply");
        assert_eq!(counted(2_914, "reply", "replies"), "2,914 replies");
    }

    #[test]
    fn writes_shares() {
        assert_eq!(share(61.0, 100.0), "61%");
        assert_eq!(share(0.2, 100.0), "<1%");
        assert_eq!(share(0.0, 100.0), "");
        assert_eq!(share(1.0, 0.0), "");
        assert_eq!(percent(0.0), "0%");
        assert_eq!(percent(1_240.0), "1,240%");
    }

    #[test]
    fn an_axis_has_few_round_lines_and_reaches_the_largest_value() {
        assert_eq!(axis(26.85, Metric::Cost), [0.0, 10.0, 20.0, 30.0]);
        assert_eq!(axis(30.0, Metric::Cost), [0.0, 10.0, 20.0, 30.0]);
        assert_eq!(axis(0.7, Metric::Cost), [0.0, 0.2, 0.4, 0.6000000000000001, 0.8]);
        assert_eq!(axis(3.0, Metric::Tokens), [0.0, 1.0, 2.0, 3.0]);
        for metric in [Metric::Cost, Metric::Tokens] {
            assert_eq!(axis(0.0, metric), [0.0]);
            assert_eq!(axis(-1.0, metric), [0.0]);
            assert_eq!(axis(f64::NAN, metric), [0.0]);
            let mut max = 0.000_1;
            while max < 1e13 {
                let lines = axis(max, metric);
                assert!((2..=5).contains(&lines.len()), "{max}: {lines:?}");
                let top = lines[lines.len() - 1];
                assert!(top >= max * (1.0 - 1e-6), "{max}: {lines:?}");
                // A column never uses less than two fifths of the height, down to the
                // smallest step.
                let smallest = if metric == Metric::Cost { 0.01 } else { 1.0 };
                assert!(max >= top * 0.4 || top <= smallest * 1.01, "{max}: {lines:?}");
                let labels: std::collections::HashSet<String> =
                    lines.iter().map(|v| axis_label(*v, metric)).collect();
                assert_eq!(labels.len(), lines.len(), "{max}: {labels:?}");
                max *= 1.137;
            }
        }
    }

    #[test]
    fn axis_labels_are_short() {
        for (v, metric, text) in [
            (0.0, Metric::Cost, "$0"),
            (30.0, Metric::Cost, "$30"),
            (0.25, Metric::Cost, "$0.25"),
            (7.5, Metric::Cost, "$7.50"),
            (1_500.0, Metric::Cost, "$1,500"),
            (0.0, Metric::Tokens, "0"),
            (50e6, Metric::Tokens, "50M"),
            (2.5e6, Metric::Tokens, "2.5M"),
        ] {
            assert_eq!(axis_label(v, metric), text);
        }
    }
}
