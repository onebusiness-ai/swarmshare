//! Stands in for `video` in command-line builds, which can't show or share a screen.

use std::sync::{Arc, atomic::AtomicBool};

use anyhow::{Result, bail};
use tokio::sync::mpsc;

#[derive(Debug)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

pub struct Encoded {
    pub key: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct Switches {
    pub stop: AtomicBool,
    pub hold: AtomicBool,
    pub key: AtomicBool,
}

pub const fn can_share() -> bool {
    false
}

pub fn allowed() -> bool {
    true
}

pub fn start(frames: mpsc::Sender<Result<Encoded>>, _: Arc<Switches>) {
    let _ = frames.try_send(Err(anyhow::anyhow!("this build can't share a screen")));
}

pub struct Decoder;

impl Decoder {
    pub fn new() -> Result<Self> {
        bail!("this build can't show a screen")
    }

    pub fn decode(&mut self, _: &[u8]) -> Result<Option<Picture>> {
        Ok(None)
    }
}
