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

use std::collections::{HashMap, HashSet};

use rand::SeedableRng;
use rand::rngs::SmallRng;
use tokio_util::sync::CancellationToken;

pub type SessionId = u64;
const FREE: SessionId = 0;

struct Session {
    keyed: bool,
    cancel: CancellationToken,
    channels: Vec<u32>,
}

pub struct Allocator {
    owner: Vec<SessionId>,
    by_class: HashMap<u8, Vec<u32>>,
    sessions: HashMap<SessionId, Session>,
    next_id: SessionId,
    rng: SmallRng,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AllocError {
    Busy(Vec<u32>),
    Exhausted { class: u8, free: usize },
}

pub struct Grant {
    pub id: SessionId,
    pub cancel: CancellationToken,
    pub channels: Vec<u32>,
    pub preempted: Vec<(SessionId, usize)>,
}

impl Allocator {
    pub fn new(classes: impl IntoIterator<Item = u8>) -> Self {
        let mut by_class: HashMap<u8, Vec<u32>> = HashMap::new();
        let mut n = 0u32;
        for c in classes {
            by_class.entry(c).or_default().push(n);
            n += 1;
        }
        Self {
            owner: vec![FREE; n as usize],
            by_class,
            sessions: HashMap::new(),
            next_id: 1,
            rng: SmallRng::from_os_rng(),
        }
    }

    pub fn allocate(
        &mut self,
        requested: &[u32],
        random_class: u8,
        random_count: usize,
        keyed: bool,
    ) -> Result<Grant, AllocError> {
        let mut busy = Vec::new();
        let mut evict: Vec<SessionId> = Vec::new();
        for &ch in requested {
            let o = self.owner[ch as usize];
            if o == FREE {
                continue;
            }
            match self.sessions.get(&o) {
                Some(s) if keyed && !s.keyed => {
                    if !evict.contains(&o) {
                        evict.push(o);
                    }
                }
                _ => busy.push(ch),
            }
        }
        if !busy.is_empty() {
            return Err(AllocError::Busy(busy));
        }

        let mut channels = requested.to_vec();
        if random_count > 0 {
            let req: HashSet<u32> = requested.iter().copied().collect();
            let candidates: Vec<u32> = self
                .by_class
                .get(&random_class)
                .map(|v| {
                    v.iter()
                        .copied()
                        .filter(|&ch| {
                            let o = self.owner[ch as usize];
                            (o == FREE || evict.contains(&o)) && !req.contains(&ch)
                        })
                        .collect()
                })
                .unwrap_or_default();
            if candidates.len() < random_count {
                return Err(AllocError::Exhausted { class: random_class, free: candidates.len() });
            }
            channels.extend(
                rand::seq::index::sample(&mut self.rng, candidates.len(), random_count)
                    .into_iter()
                    .map(|i| candidates[i]),
            );
        }

        let preempted = evict
            .into_iter()
            .map(|sid| {
                let n = self.sessions.get(&sid).map_or(0, |s| s.channels.len());
                self.release(sid, true);
                (sid, n)
            })
            .collect();

        let id = self.next_id;
        self.next_id += 1;
        for &ch in &channels {
            self.owner[ch as usize] = id;
        }
        let cancel = CancellationToken::new();
        self.sessions.insert(
            id,
            Session { keyed, cancel: cancel.clone(), channels: channels.clone() },
        );
        Ok(Grant { id, cancel, channels, preempted })
    }

    pub fn release(&mut self, id: SessionId, cancel: bool) -> bool {
        let Some(s) = self.sessions.remove(&id) else {
            return false;
        };
        if cancel {
            s.cancel.cancel();
        }
        for ch in s.channels {
            if self.owner[ch as usize] == id {
                self.owner[ch as usize] = FREE;
            }
        }
        true
    }
}
