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

mod alloc;
mod app;
mod pixels;
mod producer;
mod server;
mod stats;

use std::path::Path;
use std::process::exit;
use std::sync::Arc;

use ring::digest::{SHA256, digest};
use tokio::signal::unix::{SignalKind, signal};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{self, ServerConfig};

use crate::app::App;

const TESTING_CERT_SHA256: &str = "81cbf84301be0a4e7ecd08b78fa16e18b62a43dd15a07cbf14afefa49efbf191";

fn fatal(msg: std::fmt::Arguments) -> ! {
    log::error!("{msg}");
    exit(1)
}

fn load_tls(cert_path: &Path, key_path: &Path, installed: bool) -> Result<ServerConfig, String> {
    let certs = CertificateDer::pem_file_iter(cert_path)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("read {}: {e}", cert_path.display()))?;
    let key = PrivateKeyDer::from_pem_file(key_path).map_err(|e| format!("read {}: {e}", key_path.display()))?;
    let is_testing_cert = certs.first().is_some_and(|cert| {
        let sha256: String = digest(&SHA256, cert).as_ref().iter().map(|b| format!("{b:02x}")).collect();
        sha256 == TESTING_CERT_SHA256
    });
    if is_testing_cert {
        if installed {
            return Err(format!("{} is the testing certificate, whose private key is public", cert_path.display()));
        }
        eprint!("WARNING: USING TESTING CERTIFICATE. DO NOT USE THIS IN PRODUCTION.\n\n");
    }
    let mut provider = rustls::crypto::ring::default_provider();
    let hardware_aes =
        std::fs::read_to_string("/proc/cpuinfo").is_ok_and(|s| s.split_whitespace().any(|w| w == "aes"));
    log::info!("hardware AES: {hardware_aes}, preferring {}", if hardware_aes { "AES-GCM" } else { "ChaCha20-Poly1305" });
    provider.cipher_suites.sort_by_key(|s| s.suite().as_str().is_some_and(|n| n.contains("CHACHA20")) == hardware_aes);
    let mut cfg = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS config: {e}"))?;
    cfg.ignore_client_order = true;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(cfg)
}

fn main() {
    env_logger::init_from_env(env_logger::Env::default().default_filter_or("info"));

    // Set by systemd for the installed service; other runs use the current directory.
    let config_dir = app::env_dir("CONFIGURATION_DIRECTORY");
    let installed = config_dir.is_some();
    let config_dir = config_dir.unwrap_or_default();

    let pixels_path = config_dir.join("pixels.txt");
    let pixels = pixels::load_pixels(&pixels_path)
        .unwrap_or_else(|e| fatal(format_args!("read {}: {e}", pixels_path.display())));
    if pixels.is_empty() {
        fatal(format_args!("{} contains no pixels", pixels_path.display()));
    }

    if let Some(p) = pixels.iter().find(|p| !producer::in_image(p)) {
        fatal(format_args!("pixel {} is outside the image", p.id()));
    }

    let api_keys_path = config_dir.join("api-keys.txt");
    let api_keys = app::load_api_keys(&api_keys_path)
        .unwrap_or_else(|e| fatal(format_args!("read {}: {e}", api_keys_path.display())));
    if api_keys.is_empty() {
        log::info!("no API keys loaded");
    } else {
        log::info!("loaded {} API keys", api_keys.len());
    }

    let https_addr = std::env::args().nth(1).unwrap_or_else(|| ":8443".into());
    let http_addr = std::env::args().nth(2).unwrap_or_else(|| ":8080".into());
    let tls = load_tls(&config_dir.join("cert.pem"), &config_dir.join("key.pem"), installed)
        .unwrap_or_else(|e| fatal(format_args!("{e}")));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| fatal(format_args!("tokio runtime: {e}")));

    let app = Arc::new(App::new(pixels, api_keys));

    let bind = |addr: &str| {
        rt.block_on(server::bind(addr)).unwrap_or_else(|e| fatal(format_args!("cannot listen on {addr}: {e}")))
    };
    let https = bind(&https_addr);
    let http = bind(&http_addr);

    let reader = app.clone();
    std::thread::Builder::new()
        .name("frame-reader".into())
        .spawn(move || {
            let run = std::panic::AssertUnwindSafe(|| producer::run(&reader));
            if std::panic::catch_unwind(run).is_err() {
                fatal(format_args!("frame reader panicked"));
            }
        })
        .unwrap_or_else(|e| fatal(format_args!("cannot spawn frame reader: {e}")));

    rt.block_on(async {
        let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = server::serve(app.clone(), https, Some(TlsAcceptor::from(Arc::new(tls)))) => {}
            _ = server::serve(app.clone(), http, None) => {}
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    });
    log::info!("shut down");
    exit(0);
}
