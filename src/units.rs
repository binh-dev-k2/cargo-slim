use thiserror::Error;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;
const TIB: u64 = 1024 * GIB;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct UnitParseError(String);

pub fn parse_byte_size(input: &str) -> Result<u64, UnitParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(UnitParseError("byte size cannot be empty".to_owned()));
    }

    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(trimmed.len());
    let (num_str, unit_raw) = trimmed.split_at(split_idx);
    validate_decimal_prefix(num_str, input)?;

    let multiplier = parse_byte_unit(unit_raw.trim())?;
    scale_byte_value(num_str, multiplier, input)
}

fn validate_decimal_prefix(num_str: &str, full_input: &str) -> Result<(), UnitParseError> {
    let dot_count = num_str.bytes().filter(|&b| b == b'.').count();
    let has_digit = num_str.bytes().any(|b| b.is_ascii_digit());
    if num_str.is_empty() || !has_digit || dot_count > 1 {
        return Err(UnitParseError(format!("invalid byte size: {full_input:?}")));
    }
    Ok(())
}

fn parse_byte_unit(unit: &str) -> Result<u64, UnitParseError> {
    match unit.to_ascii_lowercase().as_str() {
        "" | "b" => Ok(1),
        "k" | "kib" => Ok(KIB),
        "kb" => Ok(1_000),
        "m" | "mib" => Ok(MIB),
        "mb" => Ok(1_000_000),
        "g" | "gib" => Ok(GIB),
        "gb" => Ok(1_000_000_000),
        "t" | "tib" => Ok(TIB),
        "tb" => Ok(1_000_000_000_000),
        _ => Err(UnitParseError(format!("unknown byte size unit: {unit:?}"))),
    }
}

fn scale_byte_value(
    num_str: &str,
    multiplier: u64,
    full_input: &str,
) -> Result<u64, UnitParseError> {
    if !num_str.contains('.') {
        let value: u64 = num_str
            .parse()
            .map_err(|_| UnitParseError(format!("invalid integer in byte size: {full_input:?}")))?;
        return value
            .checked_mul(multiplier)
            .ok_or_else(|| UnitParseError(format!("byte size overflows u64: {full_input:?}")));
    }

    let value: f64 = num_str
        .parse()
        .map_err(|_| UnitParseError(format!("invalid decimal in byte size: {full_input:?}")))?;
    let scaled = (value * (multiplier as f64)).round();
    if !(0.0..18_446_744_073_709_551_616.0).contains(&scaled) {
        return Err(UnitParseError(format!(
            "byte size out of range: {full_input:?}"
        )));
    }
    Ok(scaled as u64)
}

pub fn format_byte_size(bytes: u64) -> String {
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else if bytes < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes < TIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{:.1} TiB", bytes as f64 / TIB as f64)
    }
}

pub fn parse_optional_duration_secs(input: &str) -> Result<Option<u64>, UnitParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(UnitParseError("duration cannot be empty".to_owned()));
    }

    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "off" | "none" | "0") {
        return Ok(None);
    }

    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (num_str, unit_raw) = trimmed.split_at(split_idx);
    if num_str.is_empty() {
        return Err(UnitParseError(format!("invalid duration: {input:?}")));
    }

    let value: u64 = num_str
        .parse()
        .map_err(|_| UnitParseError(format!("invalid duration value: {input:?}")))?;
    let multiplier = parse_duration_unit(unit_raw.trim())?;

    if value == 0 {
        return Ok(None);
    }

    value
        .checked_mul(multiplier)
        .map(Some)
        .ok_or_else(|| UnitParseError(format!("duration overflows u64: {input:?}")))
}

fn parse_duration_unit(unit: &str) -> Result<u64, UnitParseError> {
    match unit.to_ascii_lowercase().as_str() {
        "s" => Ok(1),
        "m" => Ok(60),
        "h" => Ok(3_600),
        "d" => Ok(86_400),
        "w" => Ok(604_800),
        _ => Err(UnitParseError(format!("unknown duration unit: {unit:?}"))),
    }
}

pub fn format_duration_secs(secs: u64) -> String {
    if secs == 0 {
        "0s".to_owned()
    } else if secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs.is_multiple_of(3_600) {
        format!("{}h", secs / 3_600)
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_byte_sizes_binary_and_decimal() {
        assert_eq!(parse_byte_size("15G").unwrap(), 15 * 1024 * 1024 * 1024);
        assert_eq!(parse_byte_size("15 GiB").unwrap(), 15 * 1024 * 1024 * 1024);
        assert_eq!(
            parse_byte_size("1.5G").unwrap(),
            (1.5 * 1024.0 * 1024.0 * 1024.0) as u64
        );
        assert_eq!(parse_byte_size("500MB").unwrap(), 500 * 1_000_000);
        assert_eq!(parse_byte_size("1024B").unwrap(), 1024);
        assert_eq!(parse_byte_size(" 2 kib ").unwrap(), 2048);
        assert_eq!(parse_byte_size("3KB").unwrap(), 3000);
        assert_eq!(parse_byte_size("1TiB").unwrap(), 1024_u64.pow(4));
        assert_eq!(parse_byte_size("1TB").unwrap(), 1_000_000_000_000);
        assert_eq!(parse_byte_size("256").unwrap(), 256);

        assert!(parse_byte_size("").is_err());
        assert!(parse_byte_size("   ").is_err());
        assert!(parse_byte_size("-5G").is_err());
        assert!(parse_byte_size("10XB").is_err());
        assert!(parse_byte_size("1.2.3G").is_err());
        assert!(parse_byte_size("99999999999999999999T").is_err());
    }

    #[test]
    fn formats_byte_sizes() {
        assert_eq!(format_byte_size(0), "0 B");
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(2048), "2.0 KiB");
        assert_eq!(format_byte_size(512 * 1024 * 1024), "512.0 MiB");
        assert_eq!(format_byte_size(15 * 1024 * 1024 * 1024), "15.0 GiB");
        assert_eq!(format_byte_size(2 * 1024_u64.pow(4)), "2.0 TiB");
    }

    #[test]
    fn parses_optional_durations() {
        assert_eq!(
            parse_optional_duration_secs("14d").unwrap(),
            Some(14 * 86_400)
        );
        assert_eq!(
            parse_optional_duration_secs("3d").unwrap(),
            Some(3 * 86_400)
        );
        assert_eq!(parse_optional_duration_secs("1h").unwrap(), Some(3_600));
        assert_eq!(parse_optional_duration_secs("45m").unwrap(), Some(45 * 60));
        assert_eq!(parse_optional_duration_secs("10s").unwrap(), Some(10));
        assert_eq!(
            parse_optional_duration_secs("2w").unwrap(),
            Some(2 * 604_800)
        );
        assert_eq!(parse_optional_duration_secs("off").unwrap(), None);
        assert_eq!(parse_optional_duration_secs("NONE").unwrap(), None);
        assert_eq!(parse_optional_duration_secs("0").unwrap(), None);
        assert_eq!(parse_optional_duration_secs("0s").unwrap(), None);

        assert!(parse_optional_duration_secs("").is_err());
        assert!(parse_optional_duration_secs("invalid").is_err());
        assert!(parse_optional_duration_secs("-3d").is_err());
        assert!(parse_optional_duration_secs("5x").is_err());
        assert!(parse_optional_duration_secs("10").is_err());
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration_secs(0), "0s");
        assert_eq!(format_duration_secs(14 * 86_400), "14d");
        assert_eq!(format_duration_secs(3 * 3_600), "3h");
        assert_eq!(format_duration_secs(45 * 60), "45m");
        assert_eq!(format_duration_secs(10), "10s");
        assert_eq!(format_duration_secs(90), "90s");
    }
}
