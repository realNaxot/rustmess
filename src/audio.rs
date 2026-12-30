use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use cpal::{
    SampleFormat, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

use crate::media::{MediaKind, PendingMedia};

const WAVEFORM_BARS: usize = 64;

pub struct Recorder {
    _stream: Stream,
    samples: Arc<Mutex<Vec<f32>>>,
    sample_rate: u32,
    started_at: Instant,
}

impl Recorder {
    pub fn start() -> Result<Self> {
        let host = cpal::default_host();
        let device = host.default_input_device().context("No microphone found")?;
        let supported = device
            .default_input_config()
            .context("Could not query microphone configuration")?;
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let channels = config.channels as usize;
        let sample_rate = config.sample_rate.0;
        let samples: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let buf = samples.clone();

        let err_fn = |err| eprintln!("audio input error: {err}");
        let stream = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                &config,
                move |data: &[f32], _| push_mono(&buf, data, channels, |s| s),
                err_fn,
                None,
            )?,
            SampleFormat::I16 => device.build_input_stream(
                &config,
                move |data: &[i16], _| {
                    push_mono(&buf, data, channels, |s| s as f32 / i16::MAX as f32)
                },
                err_fn,
                None,
            )?,
            SampleFormat::U16 => device.build_input_stream(
                &config,
                move |data: &[u16], _| {
                    push_mono(&buf, data, channels, |s| (s as f32 - 32768.0) / 32768.0)
                },
                err_fn,
                None,
            )?,
            other => bail!("Unsupported microphone sample format: {other:?}"),
        };
        stream.play().context("Could not start microphone recording")?;
        Ok(Self { _stream: stream, samples, sample_rate, started_at: Instant::now() })
    }

    pub fn live_levels(&self) -> (Duration, Vec<u8>) {
        let guard = self.samples.lock().unwrap();
        let window = (self.sample_rate as usize / 20).max(1);
        let max_bars = 32;
        let tail_start = guard.len().saturating_sub(window * max_bars);
        let bars = guard[tail_start..]
            .chunks(window)
            .map(|chunk| {
                let peak = chunk.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                (peak.clamp(0.0, 1.0) * 255.0).round() as u8
            })
            .collect();
        (self.started_at.elapsed(), bars)
    }

    pub fn take_samples(self) -> Result<(Vec<f32>, u32)> {
        drop(self._stream);
        let samples = std::mem::take(&mut *self.samples.lock().unwrap());
        if samples.len() < (self.sample_rate as usize / 10).max(1) {
            bail!("Recording is too short");
        }
        Ok((samples, self.sample_rate))
    }
}

pub fn encode_voice(samples: Vec<f32>, sample_rate: u32) -> PendingMedia {
    let duration_ms = ((samples.len() as u64 * 1000) / sample_rate.max(1) as u64) as u32;
    let waveform = compute_waveform(&samples, WAVEFORM_BARS);

    let (data, filename, mime) = match encode_ogg_opus(&samples, sample_rate) {
        Ok(ogg) => (ogg, "voice.ogg".to_owned(), "audio/ogg".to_owned()),
        Err(_) => (encode_wav(&samples, sample_rate), "voice.wav".to_owned(), "audio/wav".to_owned()),
    };

    PendingMedia {
        kind: MediaKind::Voice,
        data,
        filename,
        mime,
        width: 0,
        height: 0,
        duration_ms,
        waveform,
        thumbnail: None,
    }
}

fn push_mono<T: Copy>(
    out: &Arc<Mutex<Vec<f32>>>,
    data: &[T],
    channels: usize,
    to_f32: impl Fn(T) -> f32,
) {
    let ch = channels.max(1);
    let mut guard = out.lock().unwrap();
    for frame in data.chunks(ch) {
        let sum: f32 = frame.iter().map(|&s| to_f32(s)).sum();
        guard.push((sum / frame.len() as f32).clamp(-1.0, 1.0));
    }
}

pub fn compute_waveform(samples: &[f32], bars: usize) -> Vec<u8> {
    if samples.is_empty() || bars == 0 {
        return Vec::new();
    }
    let step = (samples.len() as f32 / bars as f32).max(1.0);
    let peaks: Vec<f32> = (0..bars)
        .map(|i| {
            let start = (i as f32 * step) as usize;
            let end = (((i + 1) as f32 * step).ceil() as usize).min(samples.len()).max(start + 1);
            samples.get(start..end).unwrap_or(&[]).iter().map(|s| s.abs()).fold(0.0f32, f32::max)
        })
        .collect();
    let max_peak = peaks.iter().copied().fold(0.0f32, f32::max).max(0.01);
    peaks.into_iter().map(|p| ((p / max_peak).clamp(0.0, 1.0) * 255.0).round() as u8).collect()
}

pub fn encode_wav(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for &sample in samples {
        let pcm = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }
    out
}

fn encode_ogg_opus(samples: &[f32], sample_rate: u32) -> Result<Vec<u8>> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "f32le",
            "-ar",
            &sample_rate.to_string(),
            "-ac",
            "1",
            "-i",
            "pipe:0",
            "-c:a",
            "libopus",
            "-b:a",
            "24k",
            "-f",
            "ogg",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut raw = Vec::with_capacity(samples.len() * 4);
        for &s in samples {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        stdin.write_all(&raw)?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() || output.stdout.is_empty() {
        bail!("ffmpeg failed to encode opus");
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_wav_header() {
        let samples = vec![0.0, 0.5, -0.5, 1.0];
        let wav = encode_wav(&samples, 16000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8);
        assert_eq!(wav.len(), 44 + 8);
    }

    #[test]
    fn downsamples_waveform_to_64_bars() {
        let samples: Vec<f32> = (0..1000).map(|i| (i as f32 / 1000.0).sin().abs()).collect();
        let bars = compute_waveform(&samples, 64);
        assert_eq!(bars.len(), 64);
        assert!(bars.iter().copied().max().unwrap_or(0) >= 250);
    }
}
