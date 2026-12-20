// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// AirPlay stream pipeline: H.264/AAC demux, decode, and frame delivery to the
// GlideDesk UI layer (WebCodecs / MSE / Canvas).

use std::sync::Arc;
use parking_lot::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub fps: u32,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub codec: String,
}

#[derive(Debug)]
pub enum StreamFrame {
    Video { pts_us: i64, data: Vec<u8>, is_key: bool },
    Audio { pts_us: i64, data: Vec<u8> },
}

#[derive(Debug)]
pub enum StreamError {
    Demux(String),
    VideoDecode(String),
    AudioDecode(String),
    Closed,
}

#[derive(Clone)]
pub struct StreamPipeline {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    video_cfg: Option<VideoConfig>,
    audio_cfg: Option<AudioConfig>,
    running: bool,
}

impl StreamPipeline {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                video_cfg: None,
                audio_cfg: None,
                running: false,
            })),
        }
    }

    pub fn set_video_config(&self, cfg: VideoConfig) {
        self.inner.lock().video_cfg = Some(cfg);
    }

    pub fn set_audio_config(&self, cfg: AudioConfig) {
        self.inner.lock().audio_cfg = Some(cfg);
    }

    pub fn video_config(&self) -> Option<VideoConfig> {
        self.inner.lock().video_cfg.clone()
    }

    pub fn audio_config(&self) -> Option<AudioConfig> {
        self.inner.lock().audio_cfg.clone()
    }

    pub fn start(&self) {
        self.inner.lock().running = true;
    }

    pub fn stop(&self) {
        self.inner.lock().running = false;
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }
}

impl Default for StreamPipeline {
    fn default() -> Self { Self::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_config_is_stored_and_returned() {
        let p = StreamPipeline::new();
        let cfg = VideoConfig {
            width: 1920, height: 1080,
            codec: "avc1.64001E".into(), fps: 30,
            sps: vec![0, 0, 0, 1],
            pps: vec![0, 0, 0, 1],
        };
        p.set_video_config(cfg.clone());
        assert_eq!(p.video_config().unwrap(), cfg);
    }

    #[test]
    fn audio_config_is_stored_and_returned() {
        let p = StreamPipeline::new();
        let ac = AudioConfig {
            sample_rate: 44100, channels: 2,
            codec: "mp4a.40.2".into(),
        };
        p.set_audio_config(ac.clone());
        assert_eq!(p.audio_config().unwrap(), ac);
    }

    #[test]
    fn pipeline_starts_and_stops() {
        let p = StreamPipeline::new();
        assert!(!p.is_running());
        p.start();
        assert!(p.is_running());
        p.stop();
        assert!(!p.is_running());
    }

    #[test]
    fn no_video_config_initially() {
        let p = StreamPipeline::new();
        assert!(p.video_config().is_none());
    }
}
