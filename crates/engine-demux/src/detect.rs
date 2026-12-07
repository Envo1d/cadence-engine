use engine_media::ContainerFormat;

/// Recognises a container from its first bytes (at least 12 are needed).
///
/// Matroska and WebM share a signature; this returns
/// [`ContainerFormat::Matroska`] for both and the demuxer refines it from the
/// EBML `DocType`.
pub fn detect_format(header: &[u8]) -> Option<ContainerFormat> {
    // RF64 and BW64 are WAV with 64-bit sizes (EBU Tech 3306, ITU-R BS.2088).
    if header.len() >= 12
        && matches!(&header[0..4], b"RIFF" | b"RF64" | b"BW64")
        && &header[8..12] == b"WAVE"
    {
        return Some(ContainerFormat::Wav);
    }
    if header.starts_with(b"OggS") {
        return Some(ContainerFormat::Ogg);
    }
    if header.starts_with(b"fLaC") {
        return Some(ContainerFormat::Flac);
    }
    if header.len() >= 4 && header[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some(ContainerFormat::Matroska);
    }
    if header.len() >= 8 {
        // ISO BMFF: a box header (size, type) where the first box is one of
        // the boxes allowed at the start of a file.
        let kind = &header[4..8];
        if matches!(
            kind,
            b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot"
        ) {
            return Some(ContainerFormat::Mp4);
        }
    }
    // Raw MPEG audio or ADTS: a frame header (confirmed by the demuxer).
    crate::elementary::sniff(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_signatures() {
        assert_eq!(
            detect_format(b"RIFF\x24\0\0\0WAVEfmt "),
            Some(ContainerFormat::Wav)
        );
        assert_eq!(
            detect_format(&[0x1A, 0x45, 0xDF, 0xA3, 0x9F]),
            Some(ContainerFormat::Matroska)
        );
        assert_eq!(
            detect_format(b"\0\0\0\x20ftypisom\0\0\x02\0"),
            Some(ContainerFormat::Mp4)
        );
        assert_eq!(
            detect_format(b"RF64\xFF\xFF\xFF\xFFWAVEds64"),
            Some(ContainerFormat::Wav)
        );
        assert_eq!(detect_format(b"RIFF\x24\0\0\0AVI LIST"), None);
        assert_eq!(detect_format(b"ID3\x04"), None);
        assert_eq!(detect_format(b""), None);
    }
}
