//! Platform-independent text helpers that reproduce Foundation behaviour the
//! Swift helper relied on: canonical-equivalence string comparison and
//! `NSNumber.stringValue` number formatting.
use unicode_normalization::UnicodeNormalization;

/// NFC form, the representative Swift `String ==` compares by.
pub fn nfc(value: &str) -> String {
    value.nfc().collect()
}

/// Swift `String ==`: equal under Unicode canonical equivalence.
pub fn canonical_eq(left: &str, right: &str) -> bool {
    left == right || nfc(left) == nfc(right)
}

/// C `printf("%.{precision}g")` for a finite or special `f64`, with NSNumber's
/// spelling of the specials (`nan`, `inf`, `-inf`).
pub fn format_g(value: f64, precision: usize) -> String {
    let precision = precision.max(1);
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-inf" } else { "inf" }.to_owned();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.to_owned();
    }
    let scientific = format!("{:.*e}", precision - 1, value);
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("scientific formatting has an exponent");
    let exponent: i32 = exponent.parse().expect("exponent is an integer");
    if exponent < -4 || exponent >= precision as i32 {
        let mantissa = strip_fraction_zeros(mantissa);
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{mantissa}e{sign}{:02}", exponent.abs());
    }
    let decimals = (precision as i32 - 1 - exponent).max(0) as usize;
    strip_fraction_zeros(&format!("{value:.decimals$}")).to_owned()
}

fn strip_fraction_zeros(text: &str) -> &str {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        text
    }
}

/// `NSNumber.stringValue` of a Float32 CFNumber (`%0.7g`).
pub fn float32_string(value: f32) -> String {
    format_g(f64::from(value), 7)
}

/// `NSNumber.stringValue` of a Float64 CFNumber (`%0.16g`).
pub fn float64_string(value: f64) -> String {
    format_g(value, 16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_equivalence_ignores_composition() {
        assert!(canonical_eq("e\u{301}", "é"));
        assert!(canonical_eq("か\u{3099}", "が"));
        assert!(canonical_eq("が", "か\u{3099}"));
        assert!(canonical_eq("plain", "plain"));
        assert!(!canonical_eq("か", "が"));
        assert!(!canonical_eq("e", "é"));
        assert_eq!(nfc("e\u{301}"), "é");
    }

    #[test]
    fn float32_matches_nsnumber() {
        assert_eq!(float32_string(0.1), "0.1");
        assert_eq!(float32_string(1e20), "1e+20");
        assert_eq!(float32_string(1.5), "1.5");
        assert_eq!(float32_string(16777216.0), "1.677722e+07");
        assert_eq!(float32_string(123456.0), "123456");
        assert_eq!(float32_string(1234567.0), "1234567");
        assert_eq!(float32_string(-0.0), "-0");
    }

    #[test]
    fn float64_matches_nsnumber() {
        assert_eq!(float64_string(0.1), "0.1");
        assert_eq!(float64_string(0.1 + 0.2), "0.3");
        assert_eq!(float64_string(1e20), "1e+20");
        assert_eq!(float64_string(1e-5), "1e-05");
        assert_eq!(float64_string(0.0001), "0.0001");
        assert_eq!(float64_string(123456789.0), "123456789");
        assert_eq!(float64_string(123456789.125), "123456789.125");
        assert_eq!(float64_string(1e15), "1000000000000000");
        assert_eq!(float64_string(1e16), "1e+16");
        assert_eq!(float64_string(-2.5), "-2.5");
        assert_eq!(float64_string(100.0), "100");
        assert_eq!(float64_string(-0.0), "-0");
        assert_eq!(float64_string(0.0), "0");
        assert_eq!(float64_string(f64::NAN), "nan");
        assert_eq!(float64_string(f64::INFINITY), "inf");
        assert_eq!(float64_string(f64::NEG_INFINITY), "-inf");
    }

    #[test]
    fn rounding_can_carry_into_the_exponent() {
        assert_eq!(format_g(9.9999999, 7), "10");
        assert_eq!(format_g(9999999.5, 7), "1e+07");
    }
}
