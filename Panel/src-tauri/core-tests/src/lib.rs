//! Cross-crate harness: the backend modules that hold pure logic are re-included here through
//! `#[path]`, against the `AppError`/`Result` stand-ins below, so their own `#[test]`s run without
//! the Tauri app. A module joins this graph only when everything it pulls is already a dependency
//! of this manifest — `component_registry` (and with it `release_source`) stays out because
//! `release_source` needs the `reqwest` HTTP client plus the `AppError::update` family, so
//! `installer`'s two `check_requirements` call sites get the stub at the bottom of this file.
#![allow(dead_code)]

use serde::Serialize;

type Result<T> = std::result::Result<T, AppError>;

#[derive(Debug, Serialize)]
struct AppError {
    code: &'static str,
    category: &'static str,
    detail: String,
}

impl AppError {
    fn new(code: &'static str, category: &'static str, detail: impl Into<String>) -> Self {
        Self { code, category, detail: detail.into() }
    }
    fn invalid(detail: impl Into<String>) -> Self { Self::new("E1002", "validation", detail) }
    fn payload(detail: impl Into<String>) -> Self { Self::new("E1301", "payload", detail) }
    fn transaction(detail: impl Into<String>) -> Self { Self::new("E1401", "installation", detail) }
    fn transaction_io(error: std::io::Error) -> Self { Self::transaction(error.to_string()) }
    fn io(detail: impl Into<String>) -> Self { Self::new("E1402", "filesystem", detail) }
}

impl From<std::io::Error> for AppError {
    fn from(error: std::io::Error) -> Self {
        Self::io(error.to_string())
    }
}

/// Minimal stand-in for the real registry: `installer` reads only the LA bundle's
/// requirements and the check that enforces them, so this mirrors that much exactly.
mod component_registry {
    use crate::{AppError, Result};

    const BOTHIDER_API_DLL: &str =
        "addons/counterstrikesharp/shared/BotHiderApi/BotHiderApi.dll";

    #[derive(Clone, Copy)]
    pub enum Requirement {
        BotHiderApi,
    }

    pub struct Bundle {
        pub requires: &'static [Requirement],
    }

    pub const LA_PLUGIN_BUNDLE: Bundle = Bundle {
        requires: &[Requirement::BotHiderApi],
    };

    pub fn check_requirements(
        target_root: &std::path::Path,
        requirements: &[Requirement],
    ) -> Result<()> {
        for requirement in requirements {
            match requirement {
                Requirement::BotHiderApi => {
                    if !target_root.join(BOTHIDER_API_DLL).is_file() {
                        return Err(AppError::transaction(
                            "install the upstream suite first: Local Arena plugins need its BotHiderApi",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

#[path = "../../src/app_storage.rs"]
mod app_storage;
#[path = "../../src/app_version.rs"]
mod app_version;
#[path = "../../src/atomic_fs.rs"]
mod atomic_fs;
#[path = "../../src/cosmetics_source.rs"]
mod cosmetics_source;
#[path = "../../src/diagnostics.rs"]
mod diagnostics;
#[path = "../../src/installer.rs"]
mod installer;
#[path = "../../src/logging.rs"]
mod logging;
#[path = "../../src/mode_files.rs"]
mod mode_files;
#[path = "../../src/mode_layout.rs"]
mod mode_layout;
#[path = "../../src/runtime_state.rs"]
mod runtime_state;
#[path = "../../src/steam.rs"]
mod steam;
#[path = "../../src/update_core.rs"]
mod update_core;
