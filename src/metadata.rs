//! Broadcast WAV metadata: bext, iXML and friends.
//!
//! BWF timecode is stored as a sample count since midnight (bext `TimeReference`
//! and iXML `TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_*`). When the sample rate changes the
//! count has to be rescaled, or the start timecode comes out wrong.

/// Offset of `TimeReferenceLow` inside the bext chunk.
const BEXT_TIMEREF: usize = 338;
/// Size of the fixed part of the bext chunk; CodingHistory follows.
const BEXT_FIXED: usize = 602;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata {
    pub bext: Option<Vec<u8>>,
    pub ixml: Option<Vec<u8>>,
    /// `LIST` chunk payload (normally `INFO` tags).
    pub list: Option<Vec<u8>>,
    pub axml: Option<Vec<u8>>,
    /// `_PMX` (XMP) chunk.
    pub xmp: Option<Vec<u8>>,
}

impl Metadata {
    pub fn is_empty(&self) -> bool {
        self.bext.is_none()
            && self.ixml.is_none()
            && self.list.is_none()
            && self.axml.is_none()
            && self.xmp.is_none()
    }

    /// Start timecode in samples since midnight, if the file has one.
    pub fn time_reference(&self) -> Option<u64> {
        if let Some(b) = &self.bext {
            if b.len() >= BEXT_TIMEREF + 8 {
                let lo = u32::from_le_bytes(b[BEXT_TIMEREF..BEXT_TIMEREF + 4].try_into().unwrap());
                let hi =
                    u32::from_le_bytes(b[BEXT_TIMEREF + 4..BEXT_TIMEREF + 8].try_into().unwrap());
                return Some(((hi as u64) << 32) | lo as u64);
            }
        }
        let x = std::str::from_utf8(self.ixml.as_deref()?).ok()?;
        let hi: u64 = tag_value(x, "TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI")?
            .trim()
            .parse()
            .ok()?;
        let lo: u64 = tag_value(x, "TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO")?
            .trim()
            .parse()
            .ok()?;
        Some((hi << 32) | lo)
    }

    /// Copy of the metadata for a file written at `out_rate` / `out_bits`.
    pub fn for_output(
        &self,
        in_rate: u32,
        out_rate: u32,
        out_bits: u16,
        channels: u16,
    ) -> Metadata {
        let mut m = self.clone();

        if let Some(b) = &mut m.bext {
            if b.len() < BEXT_FIXED {
                b.resize(BEXT_FIXED, 0);
            }
            let tr = u64::from_le_bytes(b[BEXT_TIMEREF..BEXT_TIMEREF + 8].try_into().unwrap());
            let new = rescale(tr, in_rate, out_rate);
            b[BEXT_TIMEREF..BEXT_TIMEREF + 8].copy_from_slice(&new.to_le_bytes());

            // Append a CodingHistory line, as the BWF spec asks.
            while b.len() > BEXT_FIXED && matches!(b.last(), Some(0)) {
                b.pop();
            }
            let mode = match channels {
                1 => "mono",
                2 => "stereo",
                _ => "multitrack",
            };
            let line = format!("A=PCM,F={out_rate},W={out_bits},M={mode},T=sample_convert\r\n");
            b.extend_from_slice(line.as_bytes());
        }

        if let Some(x) = &m.ixml {
            if let Ok(s) = std::str::from_utf8(x) {
                let mut s = s.to_string();
                // Samples-since-midnight, scaled from the rate the iXML says it uses.
                let ts_rate = tag_value(&s, "TIMESTAMP_SAMPLE_RATE")
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .filter(|r| *r > 0)
                    .unwrap_or(in_rate);
                let hi = tag_value(&s, "TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI")
                    .and_then(|v| v.trim().parse::<u64>().ok());
                let lo = tag_value(&s, "TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO")
                    .and_then(|v| v.trim().parse::<u64>().ok());
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    let new = rescale((hi << 32) | lo, ts_rate, out_rate);
                    s = replace_tag(
                        &s,
                        "TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI",
                        &(new >> 32).to_string(),
                    );
                    s = replace_tag(
                        &s,
                        "TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO",
                        &(new & 0xFFFF_FFFF).to_string(),
                    );
                    s = replace_tag(&s, "TIMESTAMP_SAMPLE_RATE", &out_rate.to_string());
                }
                // The copy of bext inside iXML.
                let bhi = tag_value(&s, "BWF_TIME_REFERENCE_HIGH")
                    .and_then(|v| v.trim().parse::<u64>().ok());
                let blo = tag_value(&s, "BWF_TIME_REFERENCE_LOW")
                    .and_then(|v| v.trim().parse::<u64>().ok());
                if let (Some(hi), Some(lo)) = (bhi, blo) {
                    let new = rescale((hi << 32) | lo, in_rate, out_rate);
                    s = replace_tag(&s, "BWF_TIME_REFERENCE_HIGH", &(new >> 32).to_string());
                    s = replace_tag(
                        &s,
                        "BWF_TIME_REFERENCE_LOW",
                        &(new & 0xFFFF_FFFF).to_string(),
                    );
                }
                s = replace_tag(&s, "FILE_SAMPLE_RATE", &out_rate.to_string());
                s = replace_tag(&s, "AUDIO_BIT_DEPTH", &out_bits.to_string());
                m.ixml = Some(s.into_bytes());
            }
        }
        m
    }
}

/// Rescales a sample position from one rate to another, rounding to the nearest sample.
pub fn rescale(samples: u64, from: u32, to: u32) -> u64 {
    if from == to || from == 0 {
        return samples;
    }
    ((samples as u128 * to as u128 + from as u128 / 2) / from as u128) as u64
}

/// Contents of the first `<TAG>…</TAG>`.
pub fn tag_value<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    Some(&xml[start..end])
}

/// Replaces the contents of every `<TAG>…</TAG>`; leaves the text alone if the tag isn't there.
pub fn replace_tag(xml: &str, tag: &str, value: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(xml.len() + 16);
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = i + open.len();
        match rest[after..].find(&close) {
            Some(j) => {
                out.push_str(&rest[..after]);
                out.push_str(value);
                rest = &rest[after + j..];
            }
            None => break,
        }
    }
    out.push_str(rest);
    out
}

/// Formats samples-since-midnight as `HH:MM:SS.mmm`.
pub fn format_time_of_day(samples: u64, rate: u32) -> String {
    if rate == 0 {
        return String::new();
    }
    let ms = (samples as u128 * 1000 / rate as u128) as u64;
    let (h, m, s, ms) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rescales_timecode() {
        // 10:00:00 at 96 kHz → 10:00:00 at 48 kHz
        assert_eq!(rescale(36_000 * 96_000, 96_000, 48_000), 36_000 * 48_000);
        // 44.1 → 48
        assert_eq!(rescale(36_000 * 44_100, 44_100, 48_000), 36_000 * 48_000);
    }

    #[test]
    fn ixml_tags() {
        let x = "<BWFXML><SPEED><FILE_SAMPLE_RATE>96000</FILE_SAMPLE_RATE>\
                 <TIMESTAMP_SAMPLE_RATE>96000</TIMESTAMP_SAMPLE_RATE>\
                 <TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI>0</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_HI>\
                 <TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO>3456000000</TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO>\
                 </SPEED></BWFXML>";
        let m = Metadata {
            ixml: Some(x.as_bytes().to_vec()),
            ..Default::default()
        };
        let o = m.for_output(96_000, 48_000, 24, 4);
        let s = String::from_utf8(o.ixml.clone().unwrap()).unwrap();
        assert_eq!(tag_value(&s, "FILE_SAMPLE_RATE"), Some("48000"));
        assert_eq!(
            tag_value(&s, "TIMESTAMP_SAMPLES_SINCE_MIDNIGHT_LO"),
            Some("1728000000")
        );
        assert_eq!(o.time_reference(), Some(1_728_000_000));
    }

    #[test]
    fn labels() {
        assert_eq!(
            format_time_of_day(36_000 * 48_000 + 24_000, 48_000),
            "10:00:00.500"
        );
    }
}
