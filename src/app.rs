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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arc_swap::ArcSwap;
use bytes::Bytes;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::alloc::Allocator;
use crate::pixels::Pixel;
use crate::stats;

pub const EXPECTED_FRAME_RATE: u32 = 60;
pub const BIT_DEPTH: u32 = 16;
pub const PUBLIC_CLASSES: [u8; 2] = [1, 2];
pub const PRIVILEGED_CLASS: u8 = 1;
const FRAME_BUFFER: usize = 1024;

pub type FrameValues = Arc<[i16]>;

pub struct App {
    pub pixels: Box<[Pixel]>,
    pub ids: Box<[String]>,
    pub index: HashMap<(u16, u16), u32>,
    pub api_keys: HashSet<String>,

    pub medians: ArcSwap<Vec<i16>>,
    pub calibrated: AtomicBool,
    stats: Mutex<BTreeMap<String, Value>>,
    status: ArcSwap<Bytes>,

    pub frames: broadcast::Sender<FrameValues>,
    pub alloc: Mutex<Allocator>,

    calibration_path: PathBuf,
    stats_path: PathBuf,
}

impl App {
    pub fn new(pixels: Vec<Pixel>, api_keys: HashSet<String>) -> Self {
        let mut index = HashMap::with_capacity(pixels.len());
        for (i, p) in pixels.iter().enumerate() {
            if index.insert((p.row, p.col), i as u32).is_some() {
                log::warn!("duplicate pixel {}; the later entry wins", p.id());
            }
        }
        let state_dir = env_dir("STATE_DIRECTORY")
            .or_else(|| env_dir("XDG_CONFIG_HOME").map(|d| d.join("camentropy")))
            .or_else(|| env_dir("HOME").map(|d| d.join(".config/camentropy")))
            .unwrap_or_else(|| PathBuf::from("/var/lib/camentropy"));
        if let Err(e) = std::fs::create_dir_all(&state_dir) {
            log::warn!("cannot create {}: {e}", state_dir.display());
        }
        let calibration_path = state_dir.join("calibration.json");
        let stats_path = state_dir.join("stats.json");

        let mut medians = vec![0; pixels.len()];
        if let Some(v) = read_json(&calibration_path) {
            let saved: Option<Vec<i16>> = v
                .get("pixels_medians")
                .and_then(Value::as_array)
                .and_then(|a| a.iter().map(|x| x.as_i64()?.try_into().ok()).collect());
            match saved {
                Some(saved) if saved.len() == pixels.len() => {
                    medians = saved;
                    log::info!("loaded calibration from {}", calibration_path.display());
                }
                _ => log::warn!("ignoring {}: does not match the pixel list", calibration_path.display()),
            }
        }
        let mut stats: BTreeMap<String, Value> = stats::stat_keys().map(|k| (k, Value::Null)).collect();
        if let Some(Value::Object(saved)) = read_json(&stats_path).and_then(|mut v| v.get_mut("stats").map(Value::take))
        {
            stats = saved.into_iter().collect();
            log::info!("loaded stats from {}", stats_path.display());
        }

        let app = Self {
            ids: pixels.iter().map(Pixel::id).collect(),
            index,
            api_keys,
            medians: ArcSwap::from_pointee(medians),
            calibrated: AtomicBool::new(false),
            stats: Mutex::new(stats),
            status: ArcSwap::from_pointee(Bytes::new()),
            frames: broadcast::channel(FRAME_BUFFER).0,
            alloc: Mutex::new(Allocator::new(pixels.iter().map(|p| p.class))),
            calibration_path,
            stats_path,
            pixels: pixels.into(),
        };
        app.rebuild_status();
        app
    }

    pub fn status_json(&self) -> Bytes {
        Bytes::clone(&self.status.load())
    }

    fn rebuild_status(&self) {
        let channels: Vec<Value> = PUBLIC_CLASSES
            .iter()
            .map(|&class| {
                let ids: Vec<&str> = self
                    .pixels
                    .iter()
                    .zip(self.ids.iter())
                    .filter(|(p, _)| p.class == class)
                    .map(|(_, id)| id.as_str())
                    .collect();
                json!({ "class": class, "ids": ids })
            })
            .collect();

        let mut resp = serde_json::Map::new();
        resp.insert("bit_depth".into(), BIT_DEPTH.into());
        resp.insert("sampling_rate_hz".into(), EXPECTED_FRAME_RATE.into());
        resp.insert("ready".into(), self.calibrated.load(Ordering::Acquire).into());
        resp.insert("channels".into(), channels.into());
        for (k, v) in self.stats.lock().iter() {
            resp.insert(k.clone(), v.clone());
        }
        let mut body = serde_json::to_vec(&resp).expect("serializable");
        body.push(b'\n');
        self.status.store(Arc::new(body.into()));
    }

    pub fn set_calibration(&self, medians: Vec<i16>, new_stats: BTreeMap<String, Value>) {
        self.medians.store(Arc::new(medians));
        self.stats.lock().extend(new_stats);
        self.calibrated.store(true, Ordering::Release);
        self.rebuild_status();

        let calibration = json!({ "pixels_medians": **self.medians.load() });
        let stats = json!({ "stats": *self.stats.lock() });
        for (path, v) in [(&self.calibration_path, calibration), (&self.stats_path, stats)] {
            let tmp = path.with_extension("json.tmp");
            let data = serde_json::to_vec_pretty(&v).expect("serializable");
            if let Err(e) = std::fs::write(&tmp, data).and_then(|()| std::fs::rename(&tmp, path)) {
                log::error!("failed to write {}: {e}", path.display());
            }
        }
    }
}

fn read_json(path: &Path) -> Option<Value> {
    let data = std::fs::read(path).ok()?;
    match serde_json::from_slice(&data) {
        Ok(v) => Some(v),
        Err(e) => {
            log::warn!("cannot parse {}: {e}", path.display());
            None
        }
    }
}

pub fn env_dir(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn load_api_keys(path: &Path) -> io::Result<HashSet<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(s.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(HashSet::new()),
        Err(e) => Err(e),
    }
}
