/*
 * Copyright (C) 2026 Andika Wasisto
 *
 * This file is part of camentropy.
 *
 * camentropy is free software: you can redistribute it and/or modify it under
 * the terms of the GNU Affero General Public License as published by the Free
 * Software Foundation, either version 3 of the License, or (at your option)
 * any later version.
 *
 * camentropy is distributed in the hope that it will be useful, but WITHOUT
 * ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
 * FITNESS FOR A PARTICULAR PURPOSE.  See the GNU Affero General Public
 * License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with camentropy.  If not, see <https://www.gnu.org/licenses/>.
 */

use std::convert::Infallible;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::app::{App, EXPECTED_FRAME_RATE};
use crate::pixels::Pixel;
use crate::stats;

const PRODUCER: &str = include_str!("../frame_producer.py");
const WIDTH: u16 = 1920;
const HEIGHT: u16 = 1080;
const WARMUP_FRAMES: u64 = 131_072;
const CALIBRATION_FRAMES: u64 = 16_384;
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub fn in_image(p: &Pixel) -> bool {
    p.row < HEIGHT && p.col < WIDTH
}

pub fn run(app: &Arc<App>) {
    let mut cal = Calibrator::new();
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        let mut command = Command::new("python3");
        command.args(["-c", PRODUCER]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        // The producer holds the camera, so it must not outlive the server, even if the server is killed.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
            });
        }
        let e = match command.spawn() {
            Ok(mut child) => {
                log::info!("started frame producer (pid {})", child.id());
                let Err(e) = capture(app, &mut child, &mut cal);
                let _ = child.kill();
                match child.wait() {
                    Ok(status) => io::Error::other(format!("{e}; producer {status}")),
                    Err(_) => e,
                }
            }
            Err(e) => io::Error::other(format!("cannot run python3: {e}")),
        };
        backoff = if started.elapsed() > Duration::from_secs(60) {
            MIN_BACKOFF
        } else {
            (backoff * 2).min(MAX_BACKOFF)
        };
        log::error!("frame producer failed: {e}; restarting in {}s", backoff.as_secs());
        thread::sleep(backoff);
    }
}

fn capture(app: &Arc<App>, child: &mut Child, cal: &mut Calibrator) -> io::Result<Infallible> {
    let list: String = app.pixels.iter().map(|p| format!("{},{}\n", p.row, p.col)).collect();
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(list.as_bytes())?;
    drop(stdin);

    let frame_bytes = 2 * app.pixels.len();
    let mut out = BufReader::with_capacity(4 * frame_bytes, child.stdout.take().expect("piped stdout"));
    let mut line = String::new();
    if out.read_line(&mut line)? == 0 {
        return Err(io::Error::other("producer exited before the camera started"));
    }
    let filters = line.trim();
    if filters != "mono" {
        // The filter order, such as "RGGB", lists the two even-row columns, then the odd-row ones.
        let order = filters.as_bytes();
        if order.len() != 4 || !order.iter().all(|c| b"RGB".contains(c)) {
            crate::fatal(format_args!("unknown color filter order {filters:?}"));
        }
        let filter = |p: &Pixel| match order[usize::from(p.row % 2) * 2 + usize::from(p.col % 2)] {
            b'R' => "red",
            b'B' => "blue",
            _ => "green",
        };
        let first = &app.pixels[0];
        if let Some(p) = app.pixels.iter().find(|p| filter(p) != filter(first)) {
            crate::fatal(format_args!(
                "pixels are under different color filters: {} is {}, {} is {}",
                first.id(),
                filter(first),
                p.id(),
                filter(p)
            ));
        }
    }
    log::info!("camera opened, {} sensor", if filters == "mono" { "mono" } else { "color" });

    // Per pixel the producer sends the high 8 bits, then a byte whose low half (even columns) or high half (odd
    // columns) holds the low 4 bits.
    let shifts: Vec<u8> = app.pixels.iter().map(|p| if p.col % 2 == 0 { 0 } else { 4 }).collect();
    let mut raw = vec![0u8; frame_bytes];
    let mut values = vec![0u16; app.pixels.len()];
    loop {
        out.read_exact(&mut raw)?;
        let calibrating = cal.next_frame();
        let streaming = app.frames.receiver_count() > 0;
        if !calibrating && !streaming {
            continue;
        }
        for ((v, b), &shift) in values.iter_mut().zip(raw.chunks_exact(2)).zip(&shifts) {
            *v = u16::from(b[0]) << 4 | u16::from(b[1] >> shift & 0xf);
        }
        if streaming {
            let medians = app.medians.load();
            let frame = values.iter().zip(medians.iter()).map(|(&v, &m)| (v as i16).wrapping_sub(m)).collect();
            let _ = app.frames.send(frame);
        }
        if calibrating {
            cal.push(app, &values);
        }
    }
}

fn env_frames(name: &str, default: u64, min: u64, what: &str) -> u64 {
    let Some(v) = std::env::var_os(name) else {
        return default;
    };
    let frames = v.to_str().and_then(|v| v.parse().ok()).filter(|&frames| frames >= min).unwrap_or_else(|| {
        if min == 0 {
            crate::fatal(format_args!("{name} must be a number of frames"))
        } else {
            crate::fatal(format_args!("{name} must be a number of frames, at least {min}"))
        }
    });
    if frames != default {
        log::warn!("{what} for {frames} frames instead of {default}");
    }
    frames
}

struct Calibrator {
    warmup_left: u64,
    frames: usize,
    samples: Vec<u16>,
    filled: usize,
    started: Instant,
    done: bool,
}

impl Calibrator {
    fn new() -> Self {
        let warmup_left = env_frames("CAMENTROPY_WARMUP_FRAMES", WARMUP_FRAMES, 0, "warming up");
        // The stats need at least 4 frames.
        let frames = env_frames("CAMENTROPY_STATS_FRAMES", CALIBRATION_FRAMES, 4, "calibrating");
        let frames = usize::try_from(frames)
            .unwrap_or_else(|_| crate::fatal(format_args!("CAMENTROPY_STATS_FRAMES is too large")));
        Self {
            warmup_left,
            frames,
            samples: Vec::new(),
            filled: 0,
            started: Instant::now(),
            done: false,
        }
    }

    fn next_frame(&mut self) -> bool {
        if self.warmup_left > 0 {
            self.warmup_left -= 1;
            return false;
        }
        !self.done
    }

    fn push(&mut self, app: &Arc<App>, values: &[u16]) {
        let frames = self.frames;
        if self.filled == 0 {
            self.samples = vec![0; app.pixels.len() * frames];
            self.started = Instant::now();
            log::info!("calibrating...");
        }
        for (i, &v) in values.iter().enumerate() {
            self.samples[i * frames + self.filled] = v;
        }
        self.filled += 1;
        if self.filled < frames {
            return;
        }

        self.done = true;
        let samples = std::mem::take(&mut self.samples);
        let elapsed = self.started.elapsed();
        let fps = frames as f64 / elapsed.as_secs_f64();
        if fps < 0.95 * f64::from(EXPECTED_FRAME_RATE) {
            log::warn!("low frame rate: {fps:.2} fps");
        }
        let app = app.clone();
        let job = move || {
            let mut scratch = vec![0u16; frames];
            let medians: Vec<i16> = samples
                .chunks_exact(frames)
                .map(|channel| {
                    scratch.copy_from_slice(channel);
                    *scratch.select_nth_unstable(frames / 2).1 as i16
                })
                .collect();
            let stats = stats::compute(&samples, frames, &medians);
            app.set_calibration(medians, stats);
            log::info!("calibration complete");
        };
        if let Err(e) = thread::Builder::new().name("calibration".into()).spawn(job) {
            log::error!("cannot spawn calibration thread: {e}");
        }
    }
}
