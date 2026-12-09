//! Shared response compression for the viewer and receiver transports.
use std::io::{self, Write};

/// Encode a response with the fast, pure-Rust gzip backend.
pub fn gzip_bytes(input: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(input)?;
    encoder.finish()
}

/// Whether any explicit gzip coding has a positive, valid quality value.
/// Wildcards do not opt clients into compression.
pub fn accepts_gzip<'a>(headers: impl IntoIterator<Item = &'a str>) -> bool {
    headers
        .into_iter()
        .flat_map(|value| value.split(','))
        .any(|coding| {
            let mut parts = coding.split(';');
            if !parts
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("gzip")
            {
                return false;
            }
            let mut quality = None;
            for parameter in parts {
                let Some((name, value)) = parameter.trim().split_once('=') else {
                    return false;
                };
                if name.trim().eq_ignore_ascii_case("q") {
                    if quality.is_some() {
                        return false;
                    }
                    let Ok(value) = value.trim().parse::<f32>() else {
                        return false;
                    };
                    quality = Some(value);
                }
            }
            quality.is_none_or(|value| value > 0.0 && value <= 1.0)
        })
}

/// Decode gzip in integration fixtures without another direct dependency.
#[cfg(feature = "test-hooks")]
pub fn gunzip_bytes(input: &[u8]) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut output = Vec::new();
    flate2::read::GzDecoder::new(input).read_to_end(&mut output)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn negotiates_explicit_gzip_quality() {
        for value in ["gzip", "gzip, deflate, br", "GZIP", "br, gzip; q=0.5"] {
            assert!(accepts_gzip([value]), "{value}");
        }
        for value in [
            "gzip;q=0",
            "gzip;q=0.0",
            "gzip;q=0.000",
            "br",
            "*",
            "gzip;q=NaN",
            "gzip;q=2",
            "gzip;q=bad",
            "gzip;q=0;q=1",
        ] {
            assert!(!accepts_gzip([value]), "{value}");
        }
        assert!(!accepts_gzip([]));
        assert!(accepts_gzip(["br", "gzip"]));
    }

    #[test]
    fn gzip_round_trip() {
        let input = b"a repeated JSON response ".repeat(1024);
        let compressed = gzip_bytes(&input).unwrap();
        assert!(compressed.len() < input.len());
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(compressed.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, input);
    }
}
