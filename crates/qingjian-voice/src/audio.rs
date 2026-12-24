use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;

use crate::VoiceError;

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
pub const MAX_RECORDING_SECS: usize = 60;
pub const MAX_WAV_BYTES: usize = 2_500_000;
pub const PCM16_DPCM_DEFLATE_MAGIC: [u8; 4] = *b"QJA1";
pub const MAX_PCM16_SAMPLES: usize = (MAX_WAV_BYTES - WAV_HEADER_BYTES) / 2;

const WAV_HEADER_BYTES: usize = 44;
const DPCM_HEADER_BYTES: usize = 12;
const MIN_SAMPLE_RATE: u32 = 8_000;
const MAX_SAMPLE_RATE: u32 = 192_000;

pub(crate) fn write_wav_pcm16(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, VoiceError> {
    if sample_rate == 0 {
        return Err(VoiceError::Protocol("sample rate out of range"));
    }
    let byte_rate = sample_rate
        .checked_mul(2)
        .ok_or(VoiceError::Protocol("sample rate overflow"))?;
    let data_len_usize = samples
        .len()
        .checked_mul(2)
        .ok_or(VoiceError::Protocol("wav length overflow"))?;
    let data_len =
        u32::try_from(data_len_usize).map_err(|_| VoiceError::Protocol("wav length overflow"))?;
    let riff_len = data_len
        .checked_add(36)
        .ok_or(VoiceError::Protocol("wav length overflow"))?;

    let mut bytes = Vec::with_capacity(data_len_usize.saturating_add(WAV_HEADER_BYTES));
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&riff_len.to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(bytes)
}

pub fn encode_wav_16k(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, VoiceError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(VoiceError::Protocol("sample rate out of range"));
    }
    if sample_rate == TARGET_SAMPLE_RATE {
        ensure_wav_size_within_limit(samples.len())?;
        return write_wav_pcm16(samples, TARGET_SAMPLE_RATE);
    }

    let out_len = resampled_len(samples.len(), sample_rate, TARGET_SAMPLE_RATE);
    ensure_wav_size_within_limit(out_len)?;
    let resampled = linear_resample(samples, sample_rate, TARGET_SAMPLE_RATE, out_len);
    write_wav_pcm16(&resampled, TARGET_SAMPLE_RATE)
}

pub fn encode_pcm16_dpcm_deflate(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, VoiceError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(VoiceError::Protocol("sample rate out of range"));
    }
    if samples.len() > MAX_PCM16_SAMPLES {
        return Err(VoiceError::Protocol("audio payload exceeds limit"));
    }
    let sample_count =
        u32::try_from(samples.len()).map_err(|_| VoiceError::Protocol("audio length overflow"))?;
    let n = samples.len();
    let mut planes = vec![0u8; n * 2];
    let mut prev = 0i16;
    for (i, &sample) in samples.iter().enumerate() {
        let diff = sample.wrapping_sub(prev);
        prev = sample;
        let zz = ((diff << 1) ^ (diff >> 15)) as u16;
        planes[i] = (zz >> 8) as u8;
        planes[n + i] = zz as u8;
    }

    let mut out = Vec::with_capacity(DPCM_HEADER_BYTES + n);
    out.extend_from_slice(&PCM16_DPCM_DEFLATE_MAGIC);
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&sample_count.to_le_bytes());

    let mut encoder = DeflateEncoder::new(out, Compression::fast());
    encoder
        .write_all(&planes)
        .map_err(|_| VoiceError::Protocol("deflate encode failed"))?;
    encoder
        .finish()
        .map_err(|_| VoiceError::Protocol("deflate finish failed"))
}

pub fn decode_pcm16_dpcm_deflate(bytes: &[u8]) -> Result<(u32, Vec<i16>), VoiceError> {
    if bytes.len() < DPCM_HEADER_BYTES || bytes[0..4] != PCM16_DPCM_DEFLATE_MAGIC {
        return Err(VoiceError::Protocol("invalid dpcm deflate header"));
    }
    let sample_rate = read_u32_le(bytes, 4)?;
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(VoiceError::Protocol("sample rate out of range"));
    }
    let sample_count = read_u32_le(bytes, 8)? as usize;
    if sample_count > MAX_PCM16_SAMPLES {
        return Err(VoiceError::Protocol("audio payload exceeds limit"));
    }
    let expected_bytes = sample_count
        .checked_mul(2)
        .ok_or(VoiceError::Protocol("audio length overflow"))?;
    let limit = u64::try_from(expected_bytes)
        .ok()
        .and_then(|v| v.checked_add(1))
        .ok_or(VoiceError::Protocol("audio length overflow"))?;

    let mut planes = Vec::with_capacity(expected_bytes.min(64 * 1024));
    DeflateDecoder::new(&bytes[DPCM_HEADER_BYTES..])
        .take(limit)
        .read_to_end(&mut planes)
        .map_err(|_| VoiceError::Protocol("invalid deflate payload"))?;
    if planes.len() != expected_bytes {
        return Err(VoiceError::Protocol("dpcm deflate decoded length mismatch"));
    }

    let mut samples = Vec::with_capacity(sample_count);
    let mut prev = 0i16;
    for i in 0..sample_count {
        let zz = u16::from_be_bytes([planes[i], planes[sample_count + i]]);
        let diff = ((zz >> 1) as i16) ^ -((zz & 1) as i16);
        prev = prev.wrapping_add(diff);
        samples.push(prev);
    }
    Ok((sample_rate, samples))
}

pub fn encode_audio_16k_lossless(
    samples: &[i16],
    sample_rate: u32,
    prefer_compressed: bool,
) -> Result<(&'static str, Vec<u8>, usize), VoiceError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(VoiceError::Protocol("sample rate out of range"));
    }
    let resampled;
    let pcm: &[i16] = if sample_rate == TARGET_SAMPLE_RATE {
        ensure_wav_size_within_limit(samples.len())?;
        samples
    } else {
        let out_len = resampled_len(samples.len(), sample_rate, TARGET_SAMPLE_RATE);
        ensure_wav_size_within_limit(out_len)?;
        resampled = linear_resample(samples, sample_rate, TARGET_SAMPLE_RATE, out_len);
        &resampled
    };
    let raw_wav_bytes = pcm
        .len()
        .checked_mul(2)
        .and_then(|n| n.checked_add(WAV_HEADER_BYTES))
        .ok_or(VoiceError::Protocol("wav length overflow"))?;
    if prefer_compressed {
        let compressed = encode_pcm16_dpcm_deflate(pcm, TARGET_SAMPLE_RATE)?;
        if compressed.len() < raw_wav_bytes {
            return Ok(("pcm16_dpcm_deflate", compressed, raw_wav_bytes));
        }
    }
    let wav = write_wav_pcm16(pcm, TARGET_SAMPLE_RATE)?;
    Ok(("wav", wav, raw_wav_bytes))
}

pub fn decode_audio_pcm16(
    encoding: Option<&str>,
    bytes: &[u8],
) -> Result<(u32, Vec<i16>), VoiceError> {
    match encoding.map(str::trim) {
        None | Some("") | Some("wav") => decode_wav_pcm16(bytes),
        Some("pcm16_dpcm_deflate") => decode_pcm16_dpcm_deflate(bytes),
        Some(_) => Err(VoiceError::Protocol("unsupported audio encoding")),
    }
}

pub fn decode_wav_pcm16(wav: &[u8]) -> Result<(u32, Vec<i16>), VoiceError> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err(VoiceError::Protocol("invalid wav header"));
    }

    let mut sample_rate = None;
    let mut pcm = None;
    let mut pos = 12usize;

    while pos < wav.len() {
        let header_end = pos
            .checked_add(8)
            .ok_or(VoiceError::Protocol("wav chunk header overflow"))?;
        if header_end > wav.len() {
            return Err(VoiceError::Protocol("truncated wav chunk header"));
        }
        let id = &wav[pos..pos + 4];
        let size = read_u32_le(wav, pos + 4)? as usize;
        let data_end = header_end
            .checked_add(size)
            .ok_or(VoiceError::Protocol("wav chunk size overflow"))?;
        if data_end > wav.len() {
            return Err(VoiceError::Protocol("truncated wav chunk body"));
        }
        let body = &wav[header_end..data_end];
        match id {
            b"fmt " => {
                if body.len() < 16 {
                    return Err(VoiceError::Protocol("wav fmt chunk too short"));
                }
                let audio_format = read_u16_le(body, 0)?;
                let channels = read_u16_le(body, 2)?;
                let rate = read_u32_le(body, 4)?;
                let bits_per_sample = read_u16_le(body, 14)?;
                if audio_format != 1 || channels != 1 || bits_per_sample != 16 || rate == 0 {
                    return Err(VoiceError::Protocol("unsupported wav format"));
                }
                sample_rate = Some(rate);
            }
            b"data" => {
                if !body.len().is_multiple_of(2) {
                    return Err(VoiceError::Protocol("odd pcm16 data length"));
                }
                let mut samples = Vec::with_capacity(body.len() / 2);
                for pair in body.chunks_exact(2) {
                    samples.push(i16::from_le_bytes([pair[0], pair[1]]));
                }
                pcm = Some(samples);
            }
            _ => {}
        }
        pos = data_end.saturating_add(size % 2);
    }

    match (sample_rate, pcm) {
        (Some(rate), Some(samples)) => Ok((rate, samples)),
        _ => Err(VoiceError::Protocol("missing wav fmt or data chunk")),
    }
}

fn ensure_wav_size_within_limit(sample_count: usize) -> Result<(), VoiceError> {
    let total = sample_count
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(WAV_HEADER_BYTES))
        .ok_or(VoiceError::Protocol("wav payload exceeds limit"))?;
    if total > MAX_WAV_BYTES {
        return Err(VoiceError::Protocol("wav payload exceeds limit"));
    }
    Ok(())
}

fn resampled_len(in_len: usize, src_rate: u32, dst_rate: u32) -> usize {
    if in_len == 0 {
        return 0;
    }
    let scaled = (in_len as u128 * u128::from(dst_rate)) / u128::from(src_rate);
    usize::try_from(scaled.max(1)).unwrap_or(usize::MAX)
}

fn linear_resample(samples: &[i16], src_rate: u32, dst_rate: u32, out_len: usize) -> Vec<i16> {
    if samples.is_empty() || out_len == 0 {
        return Vec::new();
    }
    if samples.len() == 1 {
        return vec![samples[0]; out_len];
    }
    let ratio = f64::from(src_rate) / f64::from(dst_rate);
    let last = samples.len() - 1;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos as usize).min(last);
        let next = (idx + 1).min(last);
        let frac = (pos - idx as f64).clamp(0.0, 1.0);
        let s0 = f64::from(samples[idx]);
        let s1 = f64::from(samples[next]);
        let value = (s0 + (s1 - s0) * frac)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        out.push(value);
    }
    out
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, VoiceError> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or(VoiceError::Protocol("unexpected eof in wav"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, VoiceError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or(VoiceError::Protocol("unexpected eof in wav"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_encode_wav_16k_resamples_and_enforces_limit() {
        let direct_samples = vec![0i16, 1234, -4321, i16::MAX, i16::MIN];
        let direct_wav = encode_wav_16k(&direct_samples, TARGET_SAMPLE_RATE).unwrap();
        let (rate, decoded) = decode_wav_pcm16(&direct_wav).unwrap();
        assert_eq!(rate, TARGET_SAMPLE_RATE);
        assert_eq!(decoded, direct_samples);

        let src_rate = 48_000u32;
        let ramp: Vec<i16> = (0..4_800).map(|i| (i * 5) as i16).collect();
        let resampled_wav = encode_wav_16k(&ramp, src_rate).unwrap();
        let (out_rate, out_samples) = decode_wav_pcm16(&resampled_wav).unwrap();
        assert_eq!(out_rate, TARGET_SAMPLE_RATE);
        assert_eq!(out_samples.len(), 1_600);
        assert_eq!(out_samples[0], 0);
        assert!((i32::from(out_samples[100]) - 1_500).abs() <= 1);
        assert!((i32::from(out_samples[1_599]) - 23_985).abs() <= 1);

        let mut with_extra_chunk = Vec::new();
        with_extra_chunk.extend_from_slice(b"RIFF");
        let payload_size = (direct_wav.len() - 8 + 12) as u32;
        with_extra_chunk.extend_from_slice(&payload_size.to_le_bytes());
        with_extra_chunk.extend_from_slice(b"WAVE");
        with_extra_chunk.extend_from_slice(b"JUNK");
        with_extra_chunk.extend_from_slice(&3u32.to_le_bytes());
        with_extra_chunk.extend_from_slice(&[1, 2, 3, 0]);
        with_extra_chunk.extend_from_slice(&direct_wav[12..]);
        let (extra_rate, extra_samples) = decode_wav_pcm16(&with_extra_chunk).unwrap();
        assert_eq!(extra_rate, TARGET_SAMPLE_RATE);
        assert_eq!(extra_samples, direct_samples);

        assert!(encode_wav_16k(&direct_samples, 0).is_err());
        assert!(encode_wav_16k(&direct_samples, 7_999).is_err());
        assert!(encode_wav_16k(&direct_samples, 192_001).is_err());

        let too_many_16k = vec![0i16; (MAX_WAV_BYTES - WAV_HEADER_BYTES) / 2 + 1];
        assert!(encode_wav_16k(&too_many_16k, TARGET_SAMPLE_RATE).is_err());

        let too_many_48k = vec![0i16; ((MAX_WAV_BYTES - WAV_HEADER_BYTES) / 2 + 1) * 3];
        assert!(encode_wav_16k(&too_many_48k, 48_000).is_err());

        assert!(decode_wav_pcm16(b"not a wav").is_err());
        assert!(decode_wav_pcm16(&direct_wav[..direct_wav.len() - 1]).is_err());

        let mut stereo_wav = direct_wav.clone();
        stereo_wav[22..24].copy_from_slice(&2u16.to_le_bytes());
        assert!(decode_wav_pcm16(&stereo_wav).is_err());
    }

    #[test]
    fn dpcm_deflate_roundtrips_bit_exact_including_extremes_and_empty() {
        let cases: &[Vec<i16>] = &[
            Vec::new(),
            vec![0],
            vec![
                i16::MIN,
                i16::MAX,
                i16::MIN,
                i16::MAX,
                -1,
                0,
                1,
                -32767,
                32766,
            ],
            (0..4096)
                .map(|i| ((i as f64 * 0.05).sin() * 12_000.0) as i16)
                .collect(),
        ];
        for samples in cases {
            let encoded = encode_pcm16_dpcm_deflate(samples, TARGET_SAMPLE_RATE).unwrap();
            assert_eq!(&encoded[0..4], &PCM16_DPCM_DEFLATE_MAGIC);
            let (rate, decoded) = decode_audio_pcm16(Some("pcm16_dpcm_deflate"), &encoded).unwrap();
            assert_eq!(rate, TARGET_SAMPLE_RATE);
            assert_eq!(&decoded, samples);
        }
    }

    #[test]
    fn dpcm_deflate_achieves_compression_on_speech_and_falls_back_on_white_noise() {
        let speech_len = TARGET_SAMPLE_RATE as usize * 10;
        let mut speech = Vec::with_capacity(speech_len);
        for i in 0..speech_len {
            let t = i as f64 / f64::from(TARGET_SAMPLE_RATE);
            let env = if (i / 8_000) % 3 == 2 {
                0.01
            } else {
                0.35 + 0.25 * (2.0 * std::f64::consts::PI * 3.0 * t).sin()
            };
            let wave = (2.0 * std::f64::consts::PI * 220.0 * t).sin() * 0.65
                + (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 0.25
                + (2.0 * std::f64::consts::PI * 880.0 * t).sin() * 0.10;
            speech.push((wave * env * 14_000.0) as i16);
        }
        let (enc, wire, raw_wav_bytes) =
            encode_audio_16k_lossless(&speech, TARGET_SAMPLE_RATE, true).unwrap();
        assert_eq!(enc, "pcm16_dpcm_deflate");
        assert_eq!(raw_wav_bytes, speech_len * 2 + WAV_HEADER_BYTES);
        let ratio = raw_wav_bytes as f64 / wire.len() as f64;
        assert!(
            ratio >= 1.8,
            "expected >= 1.8x compression on 10s speech, got {ratio:.2}x ({} -> {})",
            raw_wav_bytes,
            wire.len()
        );
        let (rate, decoded) = decode_audio_pcm16(Some(enc), &wire).unwrap();
        assert_eq!(rate, TARGET_SAMPLE_RATE);
        assert_eq!(decoded, speech);

        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut noise = Vec::with_capacity(260_000);
        for _ in 0..260_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            noise.push(seed as i16);
        }
        let (noise_enc, noise_wire, noise_raw) =
            encode_audio_16k_lossless(&noise, TARGET_SAMPLE_RATE, true).unwrap();
        assert_eq!(noise_enc, "wav");
        assert_eq!(noise_wire.len(), noise_raw);
        let (noise_rate, noise_decoded) = decode_audio_pcm16(Some(noise_enc), &noise_wire).unwrap();
        assert_eq!(noise_rate, TARGET_SAMPLE_RATE);
        assert_eq!(noise_decoded, noise);

        let (plain_enc, plain_wire, _) =
            encode_audio_16k_lossless(&speech[..1_600], TARGET_SAMPLE_RATE, false).unwrap();
        assert_eq!(plain_enc, "wav");
        assert_eq!(
            decode_audio_pcm16(None, &plain_wire).unwrap().1,
            speech[..1_600]
        );
        assert_eq!(
            decode_audio_pcm16(Some(""), &plain_wire).unwrap().1,
            speech[..1_600]
        );
        assert!(decode_audio_pcm16(Some("opus"), &plain_wire).is_err());
    }

    #[test]
    fn dpcm_deflate_rejects_oversized_truncated_and_zip_bomb() {
        let too_many = vec![0i16; MAX_PCM16_SAMPLES + 1];
        assert!(encode_pcm16_dpcm_deflate(&too_many, TARGET_SAMPLE_RATE).is_err());

        let valid = encode_pcm16_dpcm_deflate(&[1, 2, 3, 4], TARGET_SAMPLE_RATE).unwrap();
        assert!(decode_pcm16_dpcm_deflate(&valid[..11]).is_err());
        assert!(decode_pcm16_dpcm_deflate(&valid[..valid.len() - 2]).is_err());

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(decode_pcm16_dpcm_deflate(&bad_magic).is_err());

        let mut bad_rate = valid.clone();
        bad_rate[4..8].copy_from_slice(&4_000u32.to_le_bytes());
        assert!(decode_pcm16_dpcm_deflate(&bad_rate).is_err());

        let mut bad_count = valid.clone();
        bad_count[8..12].copy_from_slice(&((MAX_PCM16_SAMPLES + 1) as u32).to_le_bytes());
        assert!(decode_pcm16_dpcm_deflate(&bad_count).is_err());

        let mut bomb = Vec::new();
        bomb.extend_from_slice(&PCM16_DPCM_DEFLATE_MAGIC);
        bomb.extend_from_slice(&TARGET_SAMPLE_RATE.to_le_bytes());
        bomb.extend_from_slice(&4u32.to_le_bytes());
        let mut enc = DeflateEncoder::new(bomb, Compression::best());
        enc.write_all(&vec![0u8; 256 * 1024]).unwrap();
        let bomb = enc.finish().unwrap();
        assert!(decode_pcm16_dpcm_deflate(&bomb).is_err());
    }
}
