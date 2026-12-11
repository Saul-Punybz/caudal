//! A small HLS playlist parser (RFC 8216 and the LL-HLS additions of its
//! successor draft): just what a pull needs. A master playlist gives its
//! variants; a media playlist gives its whole segments with their media
//! sequence numbers and the `EXT-X-MAP` (fMP4 init segment) each one
//! uses, the target duration, `EXT-X-ENDLIST`, and whether segments are
//! encrypted (`EXT-X-KEY`, which a pull cannot play).
//!
//! `EXT-X-BYTERANGE` and `EXT-X-MAP`'s `BYTERANGE` (one file per rendition,
//! segments addressed by sub-range, as Apple's examples and ffmpeg's
//! `-hls_flags single_file` write) are resolved to absolute offsets here: a
//! range without `@<offset>` starts right after the previous segment's
//! sub-range of the same resource (RFC 8216 §4.3.2.2), or, for the first
//! segment, after the init segment's; an `EXT-X-MAP` range without one
//! starts after the previous segment's, else at 0.
//!
//! LL-HLS partial segments (`EXT-X-PART`, `EXT-X-PRELOAD-HINT`) are
//! skipped: every part ends up in a whole segment, which is what is
//! fetched. Unknown tags are ignored, as the RFC asks.

use reqwest::Url;

#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    Master(Vec<Variant>),
    Media(Media),
}

/// One `EXT-X-STREAM-INF` of a master playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variant {
    pub bandwidth: u64,
    pub uri: Url,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    /// `EXT-X-TARGETDURATION`, seconds.
    pub target_duration: f64,
    /// Every whole segment, in order; `seq` counts up from
    /// `EXT-X-MEDIA-SEQUENCE`.
    pub segments: Vec<Segment>,
    pub endlist: bool,
    /// An `EXT-X-KEY` with a method other than `NONE`.
    pub encrypted: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub seq: u64,
    pub uri: Url,
    /// `EXTINF`, seconds.
    pub duration: f64,
    /// `EXT-X-BYTERANGE`: the segment is this sub-range of `uri`. `None`:
    /// the whole resource.
    pub range: Option<ByteRange>,
    /// An `EXT-X-DISCONTINUITY` precedes this segment.
    pub discontinuity: bool,
    /// The `EXT-X-MAP` in effect: the segment is fMP4 / CMAF and this is
    /// its init segment. `None`: MPEG-TS (or packed audio).
    pub map: Option<Map>,
}

/// An `EXT-X-MAP`: the fMP4 init segment, the whole of `uri` or the
/// sub-range its `BYTERANGE` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Map {
    pub uri: Url,
    pub range: Option<ByteRange>,
}

/// A sub-range of a resource (RFC 8216 §4.3.2.2), with its offset resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub offset: u64,
    /// At least 1.
    pub length: u64,
}

impl ByteRange {
    /// One past the last byte.
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.length)
    }

    /// The HTTP `Range` header value asking for it (RFC 9110 §14.1.2: the
    /// last byte is inclusive).
    pub fn header(&self) -> String {
        format!("bytes={}-{}", self.offset, self.end() - 1)
    }
}

impl std::fmt::Display for ByteRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.length, self.offset)
    }
}

/// `<n>[@<o>]`: the length and the offset, if given.
fn byte_range(value: &str) -> Option<(u64, Option<u64>)> {
    let (n, o) = match value.trim().split_once('@') {
        Some((n, o)) => (n, Some(o.trim().parse().ok()?)),
        None => (value.trim(), None),
    };
    let n: u64 = n.trim().parse().ok()?;
    (n > 0).then_some((n, o))
}

/// The range, unless it runs past `u64::MAX`.
fn checked_range(offset: u64, length: u64) -> Option<ByteRange> {
    offset.checked_add(length).map(|_| ByteRange { offset, length })
}

/// The highest-`BANDWIDTH` variant (the first of equals).
pub fn best_variant(variants: &[Variant]) -> Option<&Variant> {
    variants.iter().rev().max_by_key(|v| v.bandwidth)
}

/// Parses `text`, resolving URIs against `base` (the playlist's own URL).
pub fn parse(text: &str, base: &Url) -> Result<Playlist, String> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next().map(|l| l.trim_start_matches('\u{feff}')) != Some("#EXTM3U") {
        return Err("not an HLS playlist (no #EXTM3U)".into());
    }
    let join = |uri: &str| base.join(uri).map_err(|e| format!("segment uri {uri:?}: {e}"));

    let mut variants = Vec::new();
    let mut pending_variant: Option<u64> = None;
    let mut target_duration = None;
    let mut seq = 0u64;
    let mut segments = Vec::new();
    let mut endlist = false;
    let mut map = None;
    let mut encrypted = false;
    let mut extinf: Option<f64> = None;
    let mut discontinuity = false;
    let mut is_media = false;
    // `EXT-X-BYTERANGE` for the next segment: length, offset if given.
    let mut pending_range: Option<(u64, Option<u64>)> = None;
    // Where the previous segment's sub-range ended, and in what resource.
    let mut prev_end: Option<(Url, u64)> = None;
    let bad_range = |line: &str| format!("bad byte range (expected <length>[@<offset>], length > 0): {line:?}");

    for line in lines {
        if let Some(tag) = line.strip_prefix('#') {
            let (name, value) = tag.split_once(':').unwrap_or((tag, ""));
            match name {
                "EXT-X-STREAM-INF" => {
                    let bw = attr(value, "BANDWIDTH")
                        .and_then(|b| b.parse().ok())
                        .ok_or_else(|| format!("EXT-X-STREAM-INF without a BANDWIDTH: {line:?}"))?;
                    pending_variant = Some(bw);
                }
                "EXT-X-TARGETDURATION" => {
                    is_media = true;
                    target_duration =
                        Some(value.parse::<f64>().map_err(|_| format!("bad EXT-X-TARGETDURATION: {line:?}"))?);
                }
                "EXT-X-MEDIA-SEQUENCE" => {
                    seq = value.parse().map_err(|_| format!("bad EXT-X-MEDIA-SEQUENCE: {line:?}"))?;
                }
                "EXTINF" => {
                    is_media = true;
                    let d = value.split(',').next().unwrap_or("").trim();
                    extinf = Some(d.parse().map_err(|_| format!("bad EXTINF: {line:?}"))?);
                }
                "EXT-X-DISCONTINUITY" => discontinuity = true,
                "EXT-X-ENDLIST" => endlist = true,
                "EXT-X-BYTERANGE" => {
                    is_media = true;
                    pending_range = Some(byte_range(value).ok_or_else(|| bad_range(line))?);
                }
                "EXT-X-MAP" => {
                    let uri = attr(value, "URI").ok_or_else(|| format!("EXT-X-MAP without a URI: {line:?}"))?;
                    let uri = join(&uri)?;
                    let range = match attr(value, "BYTERANGE") {
                        // No offset: after the previous segment's sub-range of
                        // the same resource, or from its start.
                        Some(r) => {
                            let (length, offset) = byte_range(&r).ok_or_else(|| bad_range(line))?;
                            let offset = offset
                                .or_else(|| prev_end.as_ref().filter(|(u, _)| *u == uri).map(|&(_, end)| end))
                                .unwrap_or(0);
                            Some(checked_range(offset, length).ok_or_else(|| bad_range(line))?)
                        }
                        None => None,
                    };
                    map = Some(Map { uri, range });
                }
                "EXT-X-KEY" => {
                    encrypted |= attr(value, "METHOD").is_some_and(|m| m != "NONE");
                }
                _ => {}
            }
            continue;
        }
        // A URI line: a variant's playlist or a segment.
        if let Some(bandwidth) = pending_variant.take() {
            variants.push(Variant { bandwidth, uri: join(line)? });
        } else if let Some(duration) = extinf.take() {
            let uri = join(line)?;
            let range = match pending_range.take() {
                Some((length, offset)) => {
                    // No offset: right after the previous segment's sub-range
                    // of the same resource (RFC 8216 §4.3.2.2), or after the
                    // init segment's when this is the first one.
                    let after_prev = prev_end.as_ref().filter(|(u, _)| *u == uri).map(|(_, end)| *end);
                    let after_map = map.as_ref().filter(|m| m.uri == uri).and_then(|m| m.range).map(|r| r.end());
                    let offset = offset.or(after_prev).or(after_map).ok_or_else(|| {
                        format!("EXT-X-BYTERANGE without an offset, and no sub-range of {line:?} before it")
                    })?;
                    Some(checked_range(offset, length).ok_or_else(|| bad_range(line))?)
                }
                None => None,
            };
            prev_end = range.map(|r| (uri.clone(), r.end()));
            segments.push(Segment { seq, uri, duration, range, discontinuity, map: map.clone() });
            seq += 1;
            discontinuity = false;
        }
    }

    if !variants.is_empty() {
        return Ok(Playlist::Master(variants));
    }
    if !is_media {
        return Err("neither a master playlist (no EXT-X-STREAM-INF) nor a media playlist".into());
    }
    let target_duration = target_duration.ok_or("media playlist without EXT-X-TARGETDURATION")?;
    if !(target_duration > 0.0 && target_duration.is_finite()) {
        return Err(format!("EXT-X-TARGETDURATION {target_duration} is not a positive number"));
    }
    Ok(Playlist::Media(Media { target_duration, segments, endlist, encrypted }))
}

/// The value of `key` in an attribute list (`KEY=VALUE,KEY="quoted, value"`),
/// unquoted.
fn attr(list: &str, key: &str) -> Option<String> {
    let mut rest = list;
    while !rest.is_empty() {
        let (k, after) = rest.split_once('=')?;
        let (value, next) = if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"')?;
            (&q[..end], q[end + 1..].trim_start_matches(','))
        } else {
            match after.split_once(',') {
                Some((v, n)) => (v, n),
                None => (after, ""),
            }
        };
        if k.trim() == key {
            return Some(value.to_owned());
        }
        rest = next;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("http://h/live/index.m3u8").unwrap()
    }

    #[test]
    fn attributes() {
        let l = r#"BANDWIDTH=1280000,CODECS="avc1.64001f,mp4a.40.2",RESOLUTION=1280x720"#;
        assert_eq!(attr(l, "BANDWIDTH").as_deref(), Some("1280000"));
        assert_eq!(attr(l, "CODECS").as_deref(), Some("avc1.64001f,mp4a.40.2"));
        assert_eq!(attr(l, "RESOLUTION").as_deref(), Some("1280x720"));
        assert_eq!(attr(l, "FRAME-RATE"), None);
        assert_eq!(attr("METHOD=NONE", "METHOD").as_deref(), Some("NONE"));
    }

    #[test]
    fn master_picks_highest_bandwidth() {
        let text = "#EXTM3U\n#EXT-X-VERSION:3\n\
            #EXT-X-STREAM-INF:BANDWIDTH=800000,CODECS=\"avc1.4d401e,mp4a.40.2\",RESOLUTION=640x360\nlow/index.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\nhttps://cdn.example/hi.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2000000\nmid.m3u8\n";
        let Playlist::Master(v) = parse(text, &base()).unwrap() else { panic!("master") };
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].uri.as_str(), "http://h/live/low/index.m3u8");
        assert_eq!(v[2].uri.as_str(), "http://h/live/mid.m3u8");
        assert_eq!(best_variant(&v).unwrap().uri.as_str(), "https://cdn.example/hi.m3u8");
    }

    #[test]
    fn ffmpeg_live_media_playlist() {
        let text = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n\
            #EXTINF:2.000000,\nindex7.ts\n#EXTINF:1.960000,\nindex8.ts\n\
            #EXT-X-DISCONTINUITY\n#EXTINF:2.000000,\n/abs/index9.ts?x=1\n";
        let Playlist::Media(m) = parse(text, &base()).unwrap() else { panic!("media") };
        assert_eq!(m.target_duration, 2.0);
        assert!(!m.endlist && !m.encrypted);
        assert!(m.segments.iter().all(|s| s.map.is_none()));
        let seqs: Vec<u64> = m.segments.iter().map(|s| s.seq).collect();
        assert_eq!(seqs, [7, 8, 9]);
        assert_eq!(m.segments[0].uri.as_str(), "http://h/live/index7.ts");
        assert_eq!(m.segments[2].uri.as_str(), "http://h/abs/index9.ts?x=1");
        assert_eq!(m.segments[1].duration, 1.96);
        let disc: Vec<bool> = m.segments.iter().map(|s| s.discontinuity).collect();
        assert_eq!(disc, [false, false, true]);
    }

    #[test]
    fn endlist_map_key_and_ll_hls_parts() {
        let text = "#EXTM3U\r\n#EXT-X-TARGETDURATION:4\r\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0\r\n\
            #EXT-X-PART-INF:PART-TARGET=0.2\r\n#EXT-X-MAP:URI=\"init.mp4\"\r\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\r\n\
            #EXT-X-PROGRAM-DATE-TIME:2026-11-21T10:00:00Z\r\n\
            #EXT-X-PART:DURATION=0.2,URI=\"s0.p0.mp4\",INDEPENDENT=YES\r\n#EXTINF:4.0,\r\ns0.mp4\r\n\
            #EXT-X-PART:DURATION=0.2,URI=\"s1.p0.mp4\"\r\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"s1.p1.mp4\"\r\n\
            #EXT-X-ENDLIST\r\n";
        let Playlist::Media(m) = parse(text, &base()).unwrap() else { panic!("media") };
        assert_eq!(m.segments.len(), 1, "parts are not segments");
        assert_eq!(m.segments[0].seq, 0, "no EXT-X-MEDIA-SEQUENCE: starts at 0");
        assert!(m.endlist && m.encrypted);
        assert_eq!(m.segments[0].map.as_ref().unwrap().uri.as_str(), "http://h/live/init.mp4");
        assert_eq!(m.segments[0].map.as_ref().unwrap().range, None, "no BYTERANGE: the whole init");
        let none = parse("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-KEY:METHOD=NONE\n", &base()).unwrap();
        assert!(matches!(none, Playlist::Media(m) if !m.encrypted && m.segments.is_empty()));
    }

    /// Caudal's own LL-HLS after a republish with new codec settings: a
    /// discontinuity and a second `EXT-X-MAP` mid-playlist.
    #[test]
    fn a_map_per_segment() {
        let text = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:4\n\
            #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.0,\ns4.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init1.mp4\"\n\
            #EXTINF:2.0,\ns5.m4s\n#EXTINF:2.0,\ns6.m4s\n";
        let Playlist::Media(m) = parse(text, &base()).unwrap() else { panic!("media") };
        let maps: Vec<&str> = m.segments.iter().map(|s| s.map.as_ref().unwrap().uri.path()).collect();
        assert_eq!(maps, ["/live/init.mp4", "/live/init1.mp4", "/live/init1.mp4"]);
        assert!(m.segments[1].discontinuity && !m.segments[2].discontinuity);
        assert!(m.segments.iter().all(|s| s.range.is_none()));
    }

    fn range(offset: u64, length: u64) -> Option<ByteRange> {
        Some(ByteRange { offset, length })
    }

    /// Apple's bipbop_16x9 `gear5/prog_index.m3u8`: one `main.ts`, every
    /// segment an explicit `length@offset` (tab after the EXTINF comma).
    #[test]
    fn byte_ranges_explicit_ts() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:11\n#EXT-X-VERSION:4\n#EXT-X-MEDIA-SEQUENCE:0\n\
            #EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:9.9766,\t\n#EXT-X-BYTERANGE:2238516@0\nmain.ts\n\
            #EXTINF:9.9433,\t\n#EXT-X-BYTERANGE:2192644@2238516\nmain.ts\n#EXT-X-ENDLIST\n";
        let Playlist::Media(m) = parse(text, &base()).unwrap() else { panic!("media") };
        assert_eq!(m.segments.len(), 2);
        assert_eq!(m.segments[0].uri.as_str(), "http://h/live/main.ts");
        assert_eq!(m.segments[0].range, range(0, 2_238_516));
        assert_eq!(m.segments[1].range, range(2_238_516, 2_192_644));
        assert_eq!(m.segments[0].duration, 9.9766);
        assert_eq!(m.segments[1].range.unwrap().header(), "bytes=2238516-4431159");
        assert_eq!(m.segments[1].range.unwrap().to_string(), "2192644@2238516");
    }

    /// Apple's fMP4 example: `EXT-X-MAP` with `BYTERANGE="721@0"`, the
    /// segments in the same `main.mp4`.
    #[test]
    fn byte_ranges_fmp4_map() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-VERSION:7\n#EXT-X-MEDIA-SEQUENCE:1\n\
            #EXT-X-MAP:URI=\"main.mp4\",BYTERANGE=\"721@0\"\n\
            #EXTINF:6.00000,\t\n#EXT-X-BYTERANGE:5874288@721\nmain.mp4\n\
            #EXTINF:6.00000,\t\n#EXT-X-BYTERANGE:5863101@5875009\nmain.mp4\n";
        let Playlist::Media(m) = parse(text, &base()).unwrap() else { panic!("media") };
        let map = m.segments[0].map.as_ref().unwrap();
        assert_eq!(map.uri.as_str(), "http://h/live/main.mp4");
        assert_eq!(map.range, range(0, 721));
        assert_eq!(map.range.unwrap().header(), "bytes=0-720");
        assert_eq!(m.segments[0].range, range(721, 5_874_288));
        assert_eq!(m.segments[1].range, range(5_875_009, 5_863_101));
        assert_eq!(m.segments[1].seq, 2);
    }

    /// `<length>` alone continues from the previous sub-range of the same
    /// resource; the tag may come before or after `EXTINF`.
    #[test]
    fn byte_ranges_implicit_offsets() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n\
            #EXT-X-MAP:URI=\"all.mp4\",BYTERANGE=\"100\"\n\
            #EXT-X-BYTERANGE:1000\n#EXTINF:2,\nall.mp4\n\
            #EXTINF:2,\n#EXT-X-BYTERANGE:500\nall.mp4\n\
            #EXTINF:2,\n#EXT-X-BYTERANGE:300@5000\nall.mp4\n\
            #EXTINF:2,\n#EXT-X-BYTERANGE:7\nall.mp4\n\
            #EXTINF:2,\nwhole.mp4\n\
            #EXT-X-MAP:URI=\"other.mp4\",BYTERANGE=\"50\"\n\
            #EXTINF:2,\n#EXT-X-BYTERANGE:60\nother.mp4\n";
        let Playlist::Media(m) = parse(text, &base()).unwrap() else { panic!("media") };
        assert_eq!(m.segments[0].map.as_ref().unwrap().range, range(0, 100), "a MAP range alone starts at 0");
        let ranges: Vec<_> = m.segments.iter().map(|s| s.range).collect();
        assert_eq!(
            ranges,
            [
                range(100, 1000), // the first segment: after the init segment
                range(1100, 500), // after the previous segment
                range(5000, 300), // explicit
                range(5300, 7),   // after an explicit one
                None,             // the whole resource
                range(50, 60),    // after other.mp4's init
            ]
        );
        // A MAP range alone after a segment of the same file follows it.
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n#EXT-X-BYTERANGE:10@0\na.mp4\n\
            #EXT-X-MAP:URI=\"a.mp4\",BYTERANGE=\"5\"\n#EXTINF:2,\n#EXT-X-BYTERANGE:20\na.mp4\n";
        let Playlist::Media(m) = parse(text, &base()).unwrap() else { panic!("media") };
        assert_eq!(m.segments[1].map.as_ref().unwrap().range, range(10, 5));
        assert_eq!(m.segments[1].range, range(10, 20), "segments follow segments, not the init");
    }

    #[test]
    fn byte_range_refusals() {
        let pl = |body: &str| parse(&format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n{body}"), &base());
        let e = pl("#EXTINF:2,\n#EXT-X-BYTERANGE:100\na.ts\n").unwrap_err();
        assert!(e.contains("without an offset"), "the first segment needs one: {e}");
        let e = pl("#EXTINF:2,\n#EXT-X-BYTERANGE:100@0\na.ts\n#EXTINF:2,\n#EXT-X-BYTERANGE:100\nb.ts\n").unwrap_err();
        assert!(e.contains("without an offset"), "the previous range is of another file: {e}");
        let e = pl("#EXTINF:2,\na.ts\n#EXTINF:2,\n#EXT-X-BYTERANGE:100\na.ts\n").unwrap_err();
        assert!(e.contains("without an offset"), "the previous segment was the whole file: {e}");
        for bad in ["0@0", "x", "10@y", "-1@0", "", "18446744073709551615@1"] {
            let e = pl(&format!("#EXTINF:2,\n#EXT-X-BYTERANGE:{bad}\na.ts\n")).unwrap_err();
            assert!(e.contains("byte range"), "{bad:?}: {e}");
        }
        assert!(pl("#EXT-X-MAP:URI=\"i.mp4\",BYTERANGE=\"0@0\"\n").unwrap_err().contains("byte range"));
    }

    #[test]
    fn refusals() {
        assert!(parse("<html>", &base()).unwrap_err().contains("#EXTM3U"));
        assert!(parse("#EXTM3U\n#EXT-X-VERSION:3\n", &base()).is_err());
        assert!(parse("#EXTM3U\n#EXTINF:1,\na.ts\n", &base()).unwrap_err().contains("TARGETDURATION"));
        assert!(parse("#EXTM3U\n#EXT-X-TARGETDURATION:0\n", &base()).is_err());
        assert!(parse("#EXTM3U\n#EXT-X-TARGETDURATION:x\n", &base()).is_err());
        assert!(
            parse("#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=1x1\na.m3u8\n", &base()).unwrap_err().contains("BANDWIDTH")
        );
    }
}
