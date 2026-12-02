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
//! Stage 1 limits, from the design: the texture is patched into a
//! reserved atlas region at its own resolution (resampled only past
//! 512 texels), a replaced body draws no armour or layers, and the
//! clips are idle/walk/run with the head following the look angles.
//! Clips named `parallel…` layer over the main clip, as the format
//! intends (form switches, blinking, head-driven sway).
//!
//! A pack may also be dropped into the folder as a `.zip`: it is
//! unpacked into a subfolder named after it on load.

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
    /// The texture's size in texels, at its own resolution.
    texture_size: (u32, u32),
}

#[derive(Default)]
struct Inner {
    pack: Option<Arc<LoadedPack>>,
    loading: Option<mpsc::Receiver<Result<LoadedPack, String>>>,
    attempted: bool,
    /// The switch's state last frame; turning it on retries a load
    /// that already failed or never ran.
    was_on: bool,
    /// Whether the first draw of the current pack has been logged
    /// (the parallel clips found and the bones they zero out).
    draw_logged: bool,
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
/// (sorted) that holds geometry is. Files are classified by suffix,
/// or by content for plain `.json` names (the format's own layout
/// names its geometry `main.json` and its arm model `arm.json`, with
/// no suffix to go by); macOS zip junk (`__MACOSX`, `._*`) is ignored.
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
    all.retain(|rel| {
        !rel.split('/')
            .any(|part| part == "__MACOSX" || part.starts_with("._"))
    });
    all.sort();
    let is_geo_name = |rel: &str| {
        let lower = rel.to_ascii_lowercase();
        lower.ends_with(".geo.json") || lower.ends_with(".geometry.json")
    };
    // Classify plain `.json` files by content, as the format itself
    // does: a geometry holds `minecraft:geometry`, an animation file
    // holds `animations`.
    let contains = |bytes: &[u8], needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    let mut content_geo: Vec<String> = Vec::new();
    let mut content_anim: Vec<String> = Vec::new();
    for rel in &all {
        let lower = rel.to_ascii_lowercase();
        if !lower.ends_with(".json")
            || is_geo_name(rel)
            || lower.ends_with(".animation.json")
            || lower.rsplit('/').next() == Some("ysm.json")
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(dir.join(rel)) else {
            continue;
        };
        if contains(&bytes, b"minecraft:geometry") {
            content_geo.push(rel.clone());
        } else if contains(&bytes, b"\"animations\"") {
            content_anim.push(rel.clone());
        }
    }
    let is_geo = |rel: &str| is_geo_name(rel) || content_geo.iter().any(|r| r == rel);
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
        } else if is_geo(rel) {
            input
                .geo_files
                .push((name.to_string(), read().map_err(|e| e.to_string())?));
        } else if lower.ends_with(".animation.json") || content_anim.iter().any(|r| r == rel) {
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
    // The parser uses the first geometry: the body model comes
    // first — `main` by the format's naming convention, then any
    // other geometry, then the first-person arm model, which stage
    // 1 does not draw.
    input.geo_files.sort_by_key(|(name, _)| {
        let stem = name
            .rsplit('/')
            .next()
            .unwrap_or(name)
            .split('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if stem == "main" {
            0
        } else if stem == "arm" || stem.ends_with("_arm") {
            2
        } else {
            1
        }
    });
    Ok(input)
}

/// Load one pack on the worker thread: parse, convert, resample.
/// Unpack any `.zip` dropped into the pack folder into a subfolder
/// named after it, so a pack can be dropped in as the zip it was
/// shared as. A subfolder that already exists is left alone; a zip
/// that fails to unpack is taken back out and skipped, and the pack
/// search reports what it found, as before.
fn unpack_pack_zips(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut zips: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        })
        .collect();
    zips.sort();
    for zip_path in zips {
        let Some(stem) = zip_path.file_stem() else {
            continue;
        };
        let target = dir.join(stem);
        if target.exists() {
            continue;
        }
        if let Err(e) = unpack_zip(&zip_path, &target) {
            log::warn!("YSM models: could not unpack {}: {e}", zip_path.display());
            // A half-unpacked pack would shadow the zip on the next
            // attempt; take it back out.
            let _ = std::fs::remove_dir_all(&target);
        }
    }
}

fn unpack_zip(zip_path: &Path, target: &Path) -> Result<(), String> {
    use std::io::Read as _;

    let file = std::fs::File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(target).map_err(|e| e.to_string())?;
    // A pack is small; the cap only stops a zip that unpacks forever.
    const MAX_UNPACKED: u64 = 256 << 20;
    let mut written: u64 = 0;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
        if entry.is_dir() || entry.is_symlink() {
            continue;
        }
        // `enclosed_name` rejects absolute paths and `..` escapes.
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out_path = target.join(rel);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = std::fs::File::create(&out_path).map_err(|e| e.to_string())?;
        written += std::io::copy(&mut entry.take(MAX_UNPACKED - written + 1), &mut out)
            .map_err(|e| e.to_string())?;
        if written > MAX_UNPACKED {
            return Err("the zip unpacks to more than 256 MiB".into());
        }
    }
    Ok(())
}

fn load_pack(dir: &Path) -> Result<LoadedPack, String> {
    unpack_pack_zips(dir);
    let input = collect_pack(dir)?;
    let parsed = horizon_ysm::parse_pack(&input)?;
    for warning in &parsed.warnings {
        log::warn!("YSM models: {warning}");
    }
    let Some(png) = parsed.texture_png.as_deref() else {
        return Err("the pack has no texture PNG".into());
    };
    let Some((rgba, texture_w, texture_h)) = build::texture_rgba(png) else {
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
        texture_size: (texture_w, texture_h),
    })
}

/// Whether an animation is one of the format's parallel clips
/// (`parallel1`, `pre_parallel0`, …): layers over the main clip
/// rather than a state of their own.
fn is_parallel(anim_name: &str) -> bool {
    anim_name
        .rsplit('.')
        .next()
        .unwrap_or(anim_name)
        .to_lowercase()
        .contains("parallel")
}

impl Game<'_> {
    fn ysm_pack(&self) -> Option<Arc<LoadedPack>> {
        self.ysm.inner.lock().ok()?.pack.clone()
    }

    /// Once a frame (from `client_hooks_frame`): take a finished
    /// load, start one when the switch asks for it, and keep the
    /// pack texture in the atlas.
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
                        inner.draw_logged = false;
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
        // texture whenever its sprite is gone.
        if let Some(pack) = self.ysm_pack()
            && !self.gui.atlas.sprites.contains_key(TEXTURE_LOCATION)
        {
            self.store_ysm_texture(&pack);
        }
    }

    /// Patch the pack texture into the atlas region reserved for it
    /// (`hud::YSM_MODEL_SPRITE`) at its own resolution, and register
    /// the sprite the draw reads, covering exactly the texture's
    /// texels within the region.
    fn store_ysm_texture(&mut self, pack: &LoadedPack) {
        let Some(region) = self
            .gui
            .atlas
            .sprites
            .get(horizon_client::hud::YSM_MODEL_SPRITE)
            .copied()
        else {
            return;
        };
        let (atlas_w, atlas_h) = (self.gui.atlas.width as f32, self.gui.atlas.height as f32);
        let (tw, th) = pack.texture_size;
        self.gui.atlas.sprites.insert(
            TEXTURE_LOCATION.to_owned(),
            horizon_client::hud::Rect {
                u0: region.u0,
                v0: region.v0,
                u1: region.u0 + tw as f32 / atlas_w,
                v1: region.v0 + th as f32 / atlas_h,
                w: tw,
                h: th,
            },
        );
        self.map_patches.push(horizon_client::font::Patch {
            x: (region.u0 * atlas_w).round() as u32,
            y: (region.v0 * atlas_h).round() as u32,
            width: tw,
            height: th,
            rgba: pack.rgba.clone(),
        });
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
        let base_ctx = AnimCtx {
            anim_time: 0.0,
            life_time: s.age / 20.0,
            dist_moved: s.pos,
            health: m.health,
            max_health: m.attrs.max_health,
            head_yaw: s.y_rot,
            head_pitch: s.x_rot,
            close_eyes: 0.0,
        };
        let (t, ctx) = match clip {
            Some(clip) => {
                let t = clip.local_time(elapsed / 20.0);
                (
                    t,
                    AnimCtx {
                        anim_time: t,
                        ..base_ctx
                    },
                )
            }
            None => (0.0, base_ctx),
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
        // Parallel clips layer over the main clip — form switches
        // that scale one form away, blinking, head-driven sway:
        // their offsets add and their scales multiply.
        for pclip in pack.model.anims.iter().filter(|a| is_parallel(&a.name)) {
            let pt = pclip.local_time(elapsed / 20.0);
            let pctx = AnimCtx {
                anim_time: pt,
                ..ctx
            };
            for (name, pose) in poses.iter_mut() {
                let (pos, rot, scale) = pclip.pose(name, pt, &pctx);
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
        }
        // Once per pack, log what the parallel clips did to the
        // pose: which clips were found and which bones they scaled
        // to zero (a hidden alternate form). The game log is the
        // only window into a device build's behaviour here.
        if let Ok(mut inner) = self.ysm.inner.lock()
            && !inner.draw_logged
        {
            inner.draw_logged = true;
            let parallels: Vec<&str> = pack
                .model
                .anims
                .iter()
                .filter(|a| is_parallel(&a.name))
                .map(|a| a.name.as_str())
                .collect();
            let zeroed: Vec<&str> = poses
                .iter()
                .filter(|(_, p)| p[6] == 0.0 && p[7] == 0.0 && p[8] == 0.0)
                .map(|(name, _)| *name)
                .collect();
            log::info!(
                "YSM models: first draw: health {}/{} parallel clips {parallels:?} zero-scaled {zeroed:?}",
                m.health,
                m.attrs.max_health
            );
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// A pack dropped into the folder as a zip is unpacked on load
    /// and found by the pack search.
    #[test]
    fn zip_pack_is_unpacked_and_found() {
        let dir = std::env::temp_dir().join(format!("horizon-ysm-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("sample.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::write::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer.start_file("ysm.json", options).unwrap();
            writer.write_all(b"{}").unwrap();
            writer.start_file("model.geo.json", options).unwrap();
            writer.write_all(b"{}").unwrap();
            writer.finish().unwrap();
        }
        unpack_pack_zips(&dir);
        let input = collect_pack(&dir).unwrap();
        assert_eq!(input.geo_files.len(), 1);
        assert!(input.geo_files[0].0.ends_with("model.geo.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The format's own layout — geometry in a plain `main.json`,
    /// the arm model beside it, macOS zip junk alongside — is
    /// classified by content, with the body geometry first.
    #[test]
    fn plain_json_layout_is_classified_by_content() {
        let dir = std::env::temp_dir().join(format!("horizon-ysm-test2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("__MACOSX")).unwrap();
        let geo = br#"{"format_version":"1.12.0","minecraft:geometry":[]}"#;
        std::fs::write(dir.join("arm.json"), geo).unwrap();
        std::fs::write(dir.join("main.json"), geo).unwrap();
        std::fs::write(dir.join("main.animation.json"), br#"{"animations":{}}"#).unwrap();
        std::fs::write(dir.join("skin.png"), b"png").unwrap();
        std::fs::write(dir.join("__MACOSX/._skin.png"), b"junk").unwrap();
        let input = collect_pack(&dir).unwrap();
        assert_eq!(input.geo_files.len(), 2);
        assert!(input.geo_files[0].0.ends_with("main.json"));
        assert_eq!(input.anim_files.len(), 1);
        assert_eq!(input.png_files.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
