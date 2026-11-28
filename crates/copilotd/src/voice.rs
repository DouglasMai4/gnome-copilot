use std::process::Stdio;

use anyhow::{Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

const SAMPLE_RATE: usize = 16_000;
const MAX_SECONDS: usize = 30;
const MAX_BYTES: usize = SAMPLE_RATE * MAX_SECONDS * size_of::<f32>();
const MIN_SAMPLES: usize = SAMPLE_RATE / 4;
const SPEECH_PEAK: f32 = 0.01;
const LEVEL_WINDOW: usize = SAMPLE_RATE / 25 * size_of::<f32>();
const FLOOR_DB: f32 = -58.0;
const MIN_SPAN_DB: f32 = 16.0;
const PEAK_DECAY_DB: f32 = 0.3;

pub struct Recorder {
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<Vec<u8>>>,
}

impl Recorder {
    pub fn start(level: watch::Sender<f32>) -> Result<Self> {
        let mut child = Command::new("pw-record")
            .args([
                "--raw",
                "--rate",
                "16000",
                "--channels",
                "1",
                "--format",
                "f32",
            ])
            .args(["--media-role", "Communication", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context(
                "não foi possível abrir o microfone (o pw-record do PipeWire está instalado?)",
            )?;
        let mut stdout = child.stdout.take().context("pw-record sem saída")?;
        let (stop, mut stopped) = oneshot::channel();

        let task = tokio::spawn(async move {
            let mut audio = Vec::with_capacity(SAMPLE_RATE * 4 * 8);
            let mut chunk = [0u8; 4096];
            let mut mark = LEVEL_WINDOW;
            let mut meter = Meter::default();
            while audio.len() < MAX_BYTES {
                tokio::select! {
                    _ = &mut stopped => break,
                    read = stdout.read(&mut chunk) => match read? {
                        0 => break,
                        n => audio.extend_from_slice(&chunk[..n.min(MAX_BYTES - audio.len())]),
                    },
                }
                while audio.len() >= mark {
                    let value = meter.level(&samples(&audio[mark - LEVEL_WINDOW..mark]));
                    level.send_if_modified(|current| std::mem::replace(current, value) != value);
                    mark += LEVEL_WINDOW;
                }
            }
            child.kill().await.ok();
            Ok(audio)
        });
        Ok(Self { stop, task })
    }

    pub async fn stop(self) -> Result<Vec<f32>> {
        self.stop.send(()).ok();
        Ok(samples(&self.task.await??))
    }
}

pub fn has_speech(pcm: &[f32]) -> bool {
    pcm.len() >= MIN_SAMPLES && pcm.iter().any(|s| s.abs() >= SPEECH_PEAK)
}

struct Meter {
    peak_db: f32,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            peak_db: FLOOR_DB + MIN_SPAN_DB,
        }
    }
}

impl Meter {
    fn level(&mut self, window: &[f32]) -> f32 {
        let rms = (window.iter().map(|s| s * s).sum::<f32>() / window.len().max(1) as f32).sqrt();
        let db = 20.0 * rms.max(f32::EPSILON).log10();
        self.peak_db = db
            .max(self.peak_db - PEAK_DECAY_DB)
            .max(FLOOR_DB + MIN_SPAN_DB);
        ((db - FLOOR_DB) / (self.peak_db - FLOOR_DB))
            .clamp(0.0, 1.0)
            .sqrt()
    }
}

fn samples(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_le_floats_and_drops_partial_tail() {
        let bytes: Vec<u8> = [0.5f32, -1.0]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .chain([7])
            .collect();
        assert_eq!(samples(&bytes), [0.5, -1.0]);
    }

    #[test]
    fn silence_and_blips_are_not_speech() {
        assert!(!has_speech(&vec![0.002; SAMPLE_RATE]));
        assert!(!has_speech(&[0.9; 100]));
        assert!(has_speech(&[0.0, 0.3].repeat(SAMPLE_RATE)));
    }

    #[test]
    fn meter_ignores_noise_and_adapts_to_quiet_mics() {
        let mut meter = Meter::default();
        assert_eq!(meter.level(&[0.0006; 640]), 0.0);
        assert_eq!(meter.level(&[]), 0.0);
        assert!(meter.level(&[0.01; 640]) > 0.8);
        assert_eq!(meter.level(&[0.5; 640]), 1.0);
        assert!(meter.level(&[0.01; 640]) < 0.6);
        for _ in 0..200 {
            meter.level(&[0.0006; 640]);
        }
        assert!(meter.level(&[0.01; 640]) > 0.8);
    }
}
