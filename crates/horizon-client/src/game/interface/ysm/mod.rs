//! YSM-style custom player models: one model pack from the
//! `ysm-models/` folder of the game folder, drawn in place of the
//! vanilla player model — other players (the creatures geometry
//! builder) and the player themselves (the perspective builder,
//! third person only).
//!
//! Everything here is behind the `horizon-extras` feature and the
//! Extras page's switch, which is off by default; with either off,
//! nothing loads and the vanilla model draws. A pack that fails to
//! load logs why and changes nothing. The pack parsing is
//! `horizon_ysm`'s; the frame conversion and texture resampling are
//! in `build`; the settings are in `settings`.
//!
//! Stage 1 limits, from the design: the texture goes through a skin
//! slot at 64×64 (so a pack competes for skin slots and is squashed
//! to that size), a replaced body draws no armour or layers, and the
//! clips are idle/walk/run with the head following the look angles.

mod build;
mod settings;

use super::Game;
use horizon_client::mesher::Vertex;
use horizon_client::mobs::{Mob, Part, anim, render};
use horizon_ysm::model::{AnimCtx, DynModel};
use horizon_ysm::pack::PackInput;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};

/// The skin-slot location the pack texture is stored under.
const TEXTURE_LOCATION: &str = "ysm/model";

/// A loaded pack: everything a frame needs, built off-thread.
struct LoadedPack {
    /// The display name the settings page shows (`ysm.json`'s name,
    /// else the geometry id).
    name: String,
    model: DynModel,
    tree: Part,
    bind: HashMap<String, [f32; 9]>,
    rgba: Vec<u8>,
}

#[derive(Default)]
struct Inner {
    pack: Option<Arc<LoadedPack>>,
    loading: Option<mpsc::Receiver<Result<LoadedPack, String>>>,
    attempted: bool,
    /// The switch's state last frame; turning it on retries a load
    /// that already failed or never ran.
    was_on: bool,
    /// Each player's current clip and the age it started at.
    states: HashMap<u32, (String, f32)>,
}

/// The game's YSM state: the loaded pack and the load in flight.
#[derive(Default)]
pub(super) struct Ysm {
    inner: Mutex<Inner>,
}

pub(super) fn enabled() -> bool {
    cfg!(feature = "horizon-extras") && settings::on()
}

/// Register the settings store (always) and, with the feature, the
/// Extras page section. Called from `player_hooks::register`.
pub(super) fn register() -> Result<(), horizon_hooks::TooLate> {
    horizon_hooks::settings::register(&settings::STORE)?;
    if cfg!(feature = "horizon-extras") {
        horizon_hooks::pages::register(&settings::SECTION)?;
    }
    Ok(())
}

/// Collect a pack's files from a folder tree, the prototype loader's
/// rule: the root is the pack when it holds `ysm.json` or a geometry
/// file within one level; otherwise the first first-level folder
/// (sorted) that holds geometry is. Files are classified by suffix.
fn collect_pack(dir: &Path) -> Result<PackInput, String> {
    fn walk(dir: &Path, base: &Path, depth: usize, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                if depth < 8 {
                    walk(&path, base, depth + 1, out);
                }
            } else if let Ok(rel) = path.strip_prefix(base) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut all = Vec::new();
    walk(dir, dir, 0, &mut all);
    all.sort();
    let is_geo = |rel: &str| rel.to_ascii_lowercase().ends_with(".geo.json");
    let depth = |rel: &str| rel.matches('/').count();
    let root_is_pack =
        all.iter().any(|r| r == "ysm.json") || all.iter().any(|r| is_geo(r) && depth(r) <= 1);
    let base = if root_is_pack {
        String::new()
    } else {
        let mut first: Vec<&str> = all
            .iter()
            .filter(|r| is_geo(r.as_str()))
            .map(|r| r.split('/').next().unwrap_or(""))
            .collect();
        first.sort();
        first.dedup();
        match first.first() {
            Some(top) => format!("{top}/"),
            None => return Err(format!("no model pack found in {}", dir.display())),
        }
    };
    let mut input = PackInput {
        ysm_json: None,
        geo_files: Vec::new(),
        anim_files: Vec::new(),
        png_files: Vec::new(),
        has_ysm: false,
    };
    for rel in &all {
        let Some(name) = rel.strip_prefix(&base) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let read = || std::fs::read(dir.join(rel));
        if lower.ends_with(".ysm") {
            input.has_ysm = true;
        } else if is_geo(name) {
            input
                .geo_files
                .push((name.to_string(), read().map_err(|e| e.to_string())?));
        } else if lower.ends_with(".animation.json") {
            input
                .anim_files
                .push((name.to_string(), read().map_err(|e| e.to_string())?));
        } else if lower.ends_with(".png") {
            input
                .png_files
                .push((name.to_string(), read().map_err(|e| e.to_string())?));
        } else if name == "ysm.json" {
            input.ysm_json = Some(read().map_err(|e| e.to_string())?);
        }
    }
    Ok(input)
}

/// Load one pack on the worker thread: parse, convert, resample.
fn load_pack(dir: &Path) -> Result<LoadedPack, String> {
    let input = collect_pack(dir)?;
    let parsed = horizon_ysm::parse_pack(&input)?;
    for warning in &parsed.warnings {
        log::warn!("YSM models: {warning}");
    }
    let Some(png) = parsed.texture_png.as_deref() else {
        return Err("the pack has no texture PNG".into());
    };
    let Some(rgba) = build::texture_64(png) else {
        return Err(format!(
            "the pack texture {} does not decode",
            parsed.texture_name.as_deref().unwrap_or("?")
        ));
    };
    let (tree, bind) = build::build(&parsed.model);
    log::info!(
        "YSM models: loaded {} ({} bones)",
        parsed.model.geometry_id,
        parsed.model.bones.len()
    );
    let name = parsed
        .meta_name
        .clone()
        .unwrap_or_else(|| parsed.model.geometry_id.clone());
    Ok(LoadedPack {
        name,
        model: parsed.model,
        tree,
        bind,
        rgba,
    })
}

impl Game<'_> {
    fn ysm_pack(&self) -> Option<Arc<LoadedPack>> {
        self.ysm.inner.lock().ok()?.pack.clone()
    }

    /// Once a frame (from `client_hooks_frame`): take a finished
    /// load, start one when the switch asks for it, and keep the
    /// pack texture in its skin slot.
    pub(super) fn ysm_frame(&mut self) {
        if !cfg!(feature = "horizon-extras") {
            return;
        }
        let reload = settings::take_reload();
        {
            let Ok(mut inner) = self.ysm.inner.lock() else {
                return;
            };
            if let Some(rx) = &inner.loading {
                match rx.try_recv() {
                    Ok(Ok(pack)) => {
                        settings::set_status(settings::LoadStatus::Loaded(pack.name.clone()));
                        inner.pack = Some(Arc::new(pack));
                        inner.loading = None;
                    }
                    Ok(Err(e)) => {
                        log::warn!("YSM models: the pack did not load: {e}");
                        settings::set_status(settings::LoadStatus::Failed(e));
                        inner.loading = None;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => inner.loading = None,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }
            let on = settings::on();
            if on && !inner.was_on {
                inner.attempted = false;
            }
            inner.was_on = on;
            if on && (!inner.attempted || reload) && inner.loading.is_none() {
                inner.attempted = true;
                settings::set_status(settings::LoadStatus::Loading);
                // The game folder is the process working directory,
                // as the cosmetics read their folder.
                let dir = std::env::current_dir()
                    .unwrap_or_default()
                    .join("ysm-models");
                let (tx, rx) = mpsc::channel();
                inner.loading = Some(rx);
                std::thread::spawn(move || {
                    let _ = tx.send(load_pack(&dir));
                });
            }
        }
        // The atlas drops sprites it stops seeing; re-store the
        // texture whenever its slot is gone.
        if let Some(pack) = self.ysm_pack()
            && !self.gui.atlas.sprites.contains_key(TEXTURE_LOCATION)
        {
            self.store_skin(TEXTURE_LOCATION.to_owned(), pack.rgba.clone());
        }
    }

    /// Draw `m` with the loaded pack instead of the vanilla player
    /// model. True when the pack drew (the caller then skips the
    /// vanilla parts); false falls back, per call site.
    pub(super) fn ysm_draw_body(
        &self,
        m: &Mob,
        alpha: f32,
        camera: glam::DVec3,
        light: u32,
        out: &mut Vec<Vertex>,
    ) -> bool {
        if !enabled() {
            return false;
        }
        let Some(pack) = self.ysm_pack() else {
            return false;
        };
        let Some(rect) = self.gui.atlas.sprites.get(TEXTURE_LOCATION) else {
            return false;
        };
        let s = anim::state(m, alpha);
        let state = if s.speed > 0.7 {
            "run"
        } else if s.speed > 0.05 {
            "walk"
        } else {
            "idle"
        };
        let started = {
            let Ok(mut inner) = self.ysm.inner.lock() else {
                return false;
            };
            if inner.states.len() > 512 && !inner.states.contains_key(&m.id) {
                inner.states.clear();
            }
            let entry = inner
                .states
                .entry(m.id)
                .or_insert_with(|| (state.to_string(), s.age));
            if entry.0 != state {
                *entry = (state.to_string(), s.age);
            }
            entry.1
        };
        let elapsed = s.age - started;
        let clip = pack
            .model
            .anims
            .iter()
            .find(|a| a.state == state)
            .or_else(|| pack.model.anims.iter().find(|a| a.state == "idle"));
        let (t, ctx) = match clip {
            Some(clip) => {
                let t = clip.local_time(elapsed / 20.0);
                (
                    t,
                    AnimCtx {
                        anim_time: t,
                        life_time: s.age / 20.0,
                        dist_moved: s.pos,
                    },
                )
            }
            None => (
                0.0,
                AnimCtx {
                    anim_time: 0.0,
                    life_time: s.age / 20.0,
                    dist_moved: s.pos,
                },
            ),
        };
        let mut poses: HashMap<&str, [f32; 9]> = HashMap::with_capacity(pack.bind.len());
        for (name, bind) in &pack.bind {
            let mut pose = *bind;
            if let Some(clip) = clip {
                let (pos, rot, scale) = clip.pose(name, t, &ctx);
                let pos = build::conv_offset(pos);
                let rot = build::conv_rot(rot);
                pose[0] += pos[0];
                pose[1] += pos[1];
                pose[2] += pos[2];
                pose[3] += rot[0].to_radians();
                pose[4] += rot[1].to_radians();
                pose[5] += rot[2].to_radians();
                pose[6] *= scale[0];
                pose[7] *= scale[1];
                pose[8] *= scale[2];
            }
            if name.eq_ignore_ascii_case("head") {
                pose[3] += s.x_rot.to_radians();
                pose[4] += s.y_rot.to_radians();
            }
            poses.insert(name.as_str(), pose);
        }
        let pose_for = |p: &Part| poses.get(p.name.as_str()).copied().unwrap_or(p.pose);
        let base = render::base_transform(m, alpha, camera);
        let overlay = u32::from(render::red_overlay(m));
        horizon_client::mobs::render_model(
            &pack.tree,
            base,
            &pose_for,
            [rect.u0, rect.v0, rect.u1, rect.v1],
            light,
            overlay,
            out,
        );
        true
    }
}
