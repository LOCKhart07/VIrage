// SPDX-License-Identifier: GPL-3.0-or-later
//! A session in a native Linux port: the port's mod loader names the title's
//! base, installs the two hooks before the title starts and runs the worker
//! loop on a thread of the mod.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use virage_model::config::{Config, SHIPPED_INI};
use virage_model::reasons;
use virage_model::report::{BuildInfo, SystemInfo};

use super::hooks;
use super::memory::{self, Access};
use super::ui::{self, Hotkey, Toast};
use crate::image::{self, BuildCheck, Probe, Process};
use crate::runtime::{self, Runtime};
use crate::settings::Reader;
use crate::worker::{self, Context, Paths, STOP, file_name_of, file_sha256};
use crate::{error, info, log, sysinfo, title, warn};

/// What the port's mod tells about its surroundings.
pub struct Port {
    /// Its name as the notes of every run give it.
    pub name: &'static str,
    /// The mapped title image.
    pub title_base: usize,
    /// The mod's own writable folder: `VIrage.ini` (optional), `routes` and
    /// `tracks` of the player's, and `VIrage/` for the log and the results.
    pub data_dir: PathBuf,
    /// The mod's library file (hashed into every run).
    pub module: PathBuf,
    pub memory: Box<dyn Access>,
    pub toast: Toast,
}

/// A verified title with its runtime in place.
pub struct Session {
    port: &'static str,
    data_dir: PathBuf,
    module: PathBuf,
    check: BuildCheck,
    rt: &'static Runtime,
}

impl Session {
    /// Checks that the image is the supported build with every used entry
    /// intact, and sets up the runtime the hooks call into. To be called
    /// before the title runs and before the hooks are placed.
    pub fn prepare(port: Port) -> Result<Self, String> {
        memory::set_access(port.memory);
        ui::set_toast(port.toast);
        let img = match image::probe_hint(&Process, port.title_base) {
            Probe::Found(img) => img,
            other => return Err(format!("no title build {} at the port's base: {other:?}", title::BUILD_NAME)),
        };
        let check = image::verify_build(&Process, img);
        if !check.verified() {
            return Err(format!("build check failed: {}", check.problems().join("; ")));
        }
        // SAFETY: the image and every site were verified just above; the
        // start-up entries only if their own sites and globals checked out.
        let access = unsafe { crate::game::Title::new(img.base, check.startup_ready()) };
        let rt = runtime::init(access)?;
        Ok(Self { port: port.name, data_dir: port.data_dir, module: port.module, check, rt })
    }

    /// The worker loop, on a thread of its own until [`stop`]: every request
    /// flies one series. `configure` sets what the port's own settings decide,
    /// over `VIrage.ini` and the environment.
    pub fn run(self, configure: impl Fn(&mut Config)) {
        let Self { port, data_dir, module, check, rt } = self;
        log::install_panic_hook();
        let host_exe = std::env::current_exe().unwrap_or_default();
        let paths = Paths {
            ini: data_dir.join("VIrage.ini"),
            log: data_dir.join("VIrage").join("VIrage.log"),
            root: data_dir,
            module,
            host_exe,
        };
        let _ = log::open(&paths.log);
        info!("==================== session {} ====================", worker::now_utc_ms());
        info!("VIrage {} (GPL-3.0-or-later) in {port}", env!("CARGO_PKG_VERSION"));
        info!("title build {} verification: passed", title::BUILD_NAME);
        if !check.startup_ready() {
            warn!("start-up scripts: not noted ({})", check.startup_problems().join("; "));
        }
        let host_name = file_name_of(&paths.host_exe);
        let system = sysinfo::collect(None, &host_name);
        info!("system: {} {} | {} | {} MiB", system.os, system.os_build, system.cpu, system.ram_mb);
        // The running program itself, also after an update replaced its file.
        let port_sha256 = file_sha256(Path::new("/proc/self/exe")).unwrap_or_default();
        let mod_sha256 = file_sha256(&paths.module).unwrap_or_default();
        info!("sha256 of {host_name}: {port_sha256}");
        info!("sha256 of {}: {mod_sha256}", file_name_of(&paths.module));
        let fixed = Fixed { port, paths, check, system, mod_sha256, port_sha256 };
        let mut hotkey = Hotkey;
        let mut broken = false;
        while !STOP.load(Ordering::Relaxed) {
            log::flush();
            if hotkey.pressed() && !broken {
                let series = AssertUnwindSafe(|| fixed.requested(rt, &mut hotkey, &configure));
                if catch_unwind(series).is_err() {
                    // The hooks stay open until the player is back.
                    broken = true;
                    rt.with_engine(|e| e.cancel(reasons::INTERNAL_ERROR));
                    error!("internal error in the worker thread (see the PANIC line): no further series");
                    ui::toast("VIrage stopped after an internal error. Restart the game", 6_000);
                }
            }
            if hooks::close_when_settled(rt) {
                info!("hooks closed until the next series");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        hooks::close();
        log::flush();
    }
}

/// Ends [`Session::run`]: a flight ends at once, without waiting for another
/// frame, and its run is written as invalid. The caller joins the thread.
pub fn stop() {
    STOP.store(true, Ordering::Relaxed);
}

/// INI (the shipped settings when there is none), environment, then the
/// port's own settings.
fn session_config(
    ini: Option<&[u8]>,
    env: impl Fn(&str) -> Option<String>,
    configure: impl Fn(&mut Config),
    warnings: &mut Vec<String>,
) -> Config {
    let mut c = Config::parse(&ini.map_or(SHIPPED_INI.into(), String::from_utf8_lossy), warnings);
    c.apply_env(env, warnings);
    configure(&mut c);
    if c.auto_start || c.exit_after_run {
        // Both belong to an unattended run, which needs a start without the
        // player's save. This port has none, so a series starts by hand only.
        warnings.push("auto_start and exit_after_run are not available on this port: ignored".to_owned());
        (c.auto_start, c.exit_after_run) = (false, false);
    }
    c
}

/// What stays the same for every series of the session.
struct Fixed {
    port: &'static str,
    paths: Paths,
    check: BuildCheck,
    system: SystemInfo,
    mod_sha256: String,
    port_sha256: String,
}

impl Fixed {
    fn requested(&self, rt: &'static Runtime, hotkey: &mut Hotkey, configure: impl Fn(&mut Config)) {
        if let Some(why) = worker::runtime_fault(rt) {
            warn!("start ignored: {why}");
            return ui::toast("VIrage stopped after an internal error. Restart the game", 6_000);
        }
        if !rt.title.live().world_live() {
            warn!("start ignored: the world is not live (menu, pause or loading)");
            return ui::toast("VIrage: not in the game world", 4_000);
        }
        match self.context(configure) {
            Ok(mut ctx) => {
                info!("route {} ({} run(s))", ctx.config.route.display(), ctx.config.run_plan().len());
                // Gone within the second the background is sampled before the
                // flight and the flight's own warm-up.
                ui::toast("VIrage: starting. Press the key again to cancel", 2_000);
                hooks::open();
                worker::run_passes(&mut ctx, rt, hotkey);
                info!("{}", hooks::cost_text(rt.qpc_freq));
            }
            Err(e) => {
                // A track's errors quote its full path.
                let e = e.replace(&*self.paths.root.to_string_lossy(), "<path>");
                error!("series not started: {e}");
                ui::toast(&format!("VIrage: {e}"), 8_000);
            }
        }
    }

    /// Settings and route as they are now, so a change needs no restart.
    fn context(&self, configure: impl Fn(&mut Config)) -> Result<Context, String> {
        let mut warnings = Vec::new();
        let ini = std::fs::read(&self.paths.ini).ok();
        let config = session_config(ini.as_deref(), |k| std::env::var(k).ok(), configure, &mut warnings);
        for w in &warnings {
            warn!("{w}");
        }
        let passes = worker::load_routes(&self.paths.root, &config)?;
        let route = passes[0].clone();
        let mut notes: Vec<String> = warnings.iter().map(|w| format!("config: {w}")).collect();
        notes.push(format!(
            "flown in {} on Linux: its upscaler and frame generation are not checked, and GPU load and video memory are not sampled",
            self.port
        ));
        if !worker::is_track(&config) {
            notes.extend(route.note.clone());
        }
        let img = self.check.image;
        Ok(Context {
            env: worker::effective_env(&config, &route.route),
            config,
            paths: self.paths.clone(),
            route,
            passes,
            build: BuildInfo {
                title_build: title::BUILD_NAME.to_owned(),
                verified: true,
                image_base: img.base as u64,
                base_source: img.source.name().to_owned(),
                pe_timestamp: img.pe.map(|p| p.timestamp),
                sites: self.check.site_list(),
            },
            system: self.system.clone(),
            mod_sha256: self.mod_sha256.clone(),
            port_sha256: self.port_sha256.clone(),
            notes,
            dxgi: None,
            settings: Reader::new(&self.check),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ports_settings_win_and_unattended_switches_are_refused() {
        let ini = b"[VIrage]\nmeasured_runs = 4\nlabel = mine\nauto_start = true\n";
        let env = |k: &str| match k {
            "VIRAGE_RUNS" => Some("5".to_owned()),
            "VIRAGE_EXIT" => Some("1".to_owned()),
            _ => None,
        };
        let mut warnings = Vec::new();
        let c = session_config(Some(ini), env, |c| c.measured_runs = 3, &mut warnings);
        assert_eq!((c.measured_runs, c.label.as_str()), (3, "mine"));
        assert!(!c.auto_start && !c.exit_after_run);
        assert!(warnings.iter().any(|w| w.contains("not available on this port")), "{warnings:?}");

        // Without an INI the shipped settings apply, without a warning.
        let mut warnings = Vec::new();
        let c = session_config(None, |_| None, |_| {}, &mut warnings);
        assert_eq!(c.route, Path::new(r"routes\city_60s.flight"));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_base_without_the_title_is_refused() {
        let port = Port {
            name: "test",
            title_base: 0x1_0000,
            data_dir: PathBuf::new(),
            module: PathBuf::new(),
            memory: Box::new(crate::testmem::OwnProcess),
            toast: Box::new(|_, _| {}),
        };
        let e = Session::prepare(port).err().expect("no title is mapped there");
        assert!(e.contains(title::BUILD_NAME), "{e}");
    }
}
