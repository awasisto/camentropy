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

use std::collections::BTreeMap;
use std::thread;

use serde_json::Value;

const MAX_LAG: usize = 9;
const N_STATS: usize = 4 + MAX_LAG;
const SAMPLE_SIZE_KEY: &str = "stats_sample_size";

fn stat_name(i: usize) -> String {
    match i {
        0 => "mean".into(),
        1 => "variance".into(),
        2 => "kurtosis".into(),
        3 => "skewness".into(),
        _ => format!("autocorrelation_lag_{}", i - 3),
    }
}

pub fn stat_keys() -> impl Iterator<Item = String> {
    (0..N_STATS)
        .map(|i| format!("expected_channel_{}", stat_name(i)))
        .chain(std::iter::once(SAMPLE_SIZE_KEY.into()))
}

fn mean(x: &[f64]) -> f64 {
    x.iter().sum::<f64>() / x.len() as f64
}

fn mean_variance(x: &[f64]) -> (f64, f64) {
    let m = mean(x);
    let (mut ss, mut comp) = (0.0, 0.0);
    for &v in x {
        let d = v - m;
        ss += d * d;
        comp += d;
    }
    let n = x.len() as f64;
    (m, (ss - comp * comp / n) / (n - 1.0))
}

fn correlation(x: &[f64], y: &[f64]) -> f64 {
    let (xu, yu) = (mean(x), mean(y));
    let (mut sxx, mut syy, mut sxy, mut xc, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (&xv, &yv) in x.iter().zip(y) {
        let (xd, yd) = (xv - xu, yv - yu);
        sxx += xd * xd;
        syy += yd * yd;
        sxy += xd * yd;
        xc += xd;
        yc += yd;
    }
    let n = x.len() as f64;
    sxx -= xc * xc / n;
    syy -= yc * yc / n;
    sxy -= xc * yc / n;
    sxy / (sxx * syy).sqrt()
}

fn channel_stats(f: &[f64]) -> [f64; N_STATS] {
    let (m, var) = mean_variance(f);
    let std = var.sqrt();
    let (mut s3, mut s4) = (0.0, 0.0);
    for &v in f {
        let z = (v - m) / std;
        let z2 = z * z;
        s3 += z2 * z;
        s4 += z2 * z2;
    }
    let n = f.len() as f64;
    let skew = s3 * (n / (n - 1.0)) * (1.0 / (n - 2.0));
    let kurt_mul = (((n + 1.0) / (n - 1.0)) * n) / (n - 2.0) / (n - 3.0);
    let kurt_off = 3.0 * ((n - 1.0) / (n - 2.0)) * ((n - 1.0) / (n - 3.0));

    let mut out = [0.0; N_STATS];
    out[0] = m;
    out[1] = var;
    out[2] = s4 * kurt_mul - kurt_off;
    out[3] = skew;
    for lag in 1..=MAX_LAG {
        out[3 + lag] = if lag < f.len() {
            correlation(&f[..f.len() - lag], &f[lag..])
        } else {
            f64::NAN
        };
    }
    out
}

pub fn compute(samples: &[u16], len: usize, medians: &[i16]) -> BTreeMap<String, Value> {
    let n = medians.len();
    let mut per = vec![[0.0f64; N_STATS]; n];
    if n > 0 && len > 0 {
        let threads = thread::available_parallelism().map_or(1, |t| t.get()).min(n);
        let chunk = n.div_ceil(threads);
        thread::scope(|s| {
            for (ci, out) in per.chunks_mut(chunk).enumerate() {
                s.spawn(move || {
                    let mut f = vec![0.0f64; len];
                    for (k, o) in out.iter_mut().enumerate() {
                        let i = ci * chunk + k;
                        let med = f64::from(medians[i]);
                        for (dst, &v) in f.iter_mut().zip(&samples[i * len..(i + 1) * len]) {
                            *dst = f64::from(v) - med;
                        }
                        *o = channel_stats(&f);
                    }
                });
            }
        });
    }

    let mut col = vec![0.0f64; n];
    let mut out: BTreeMap<String, Value> = (0..N_STATS)
        .map(|s| {
            for (c, p) in col.iter_mut().zip(&per) {
                *c = p[s];
            }
            let (m, var) = mean_variance(&col);
            (
                format!("expected_channel_{}", stat_name(s)),
                Value::String(format!("{m:.5} ± {:.5}", var.sqrt())),
            )
        })
        .collect();
    out.insert(SAMPLE_SIZE_KEY.into(), len.into());
    out
}
