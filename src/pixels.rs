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

use std::io;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Pixel {
    pub row: u16,
    pub col: u16,
    pub class: u8,
}

impl Pixel {
    pub fn id(&self) -> String {
        format!("{}_{}", self.row, self.col)
    }
}

pub fn parse_id(s: &str) -> Option<(u16, u16)> {
    let (r, c) = s.trim().split_once('_')?;
    Some((r.parse().ok()?, c.parse().ok()?))
}

pub fn load_pixels(path: impl AsRef<Path>) -> io::Result<Vec<Pixel>> {
    let text = std::fs::read_to_string(path)?;
    let pixels: Vec<Pixel> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(',').map(str::trim);
            Some(Pixel {
                row: fields.next()?.parse().ok()?,
                col: fields.next()?.parse().ok()?,
                class: fields.next()?.parse().ok()?,
            })
        })
        .collect();
    log::info!("loaded {} pixels", pixels.len());
    Ok(pixels)
}
