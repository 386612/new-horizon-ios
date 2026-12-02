//! Golden tests against the project's original sample pack: the
//! parser's output for it is known exactly (it matches the reference
//! converter's output for the same pack, checked when the parser was
//! first ported). The pack is parsed from the working tree's copy
//! (`~/workspace/ysm-hmod/out/sample-pack`) when it is there, and
//! from the in-repo fixture copy otherwise; both are the same files.

use horizon_ysm::pack::{PackInput, parse_pack};
use std::path::{Path, PathBuf};

fn sample_pack_dir() -> PathBuf {
    let external = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../out/sample-pack");
    if external.join("ysm.json").is_file() {
        return external;
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample-pack")
}

fn collect(dir: &Path, base: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect(&path, base, out);
        } else {
            out.push(path.strip_prefix(base).unwrap().to_path_buf());
        }
    }
}

/// Minimal standard-base64 decoder for the texture fixture above;
/// whitespace and any other non-alphabet bytes are skipped.
fn base64_decode(text: &str) -> Vec<u8> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits = 0;
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        let Some(v) = value(byte) else { continue };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn input_from(dir: &Path) -> PackInput {
    let mut rels = Vec::new();
    collect(dir, dir, &mut rels);
    let mut rel_names: Vec<String> = rels
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    rel_names.sort();
    let read = |rel: &str| std::fs::read(dir.join(rel)).unwrap();
    let mut input = PackInput {
        ysm_json: None,
        geo_files: Vec::new(),
        anim_files: Vec::new(),
        png_files: Vec::new(),
        has_ysm: false,
    };
    for rel in &rel_names {
        let lower = rel.to_ascii_lowercase();
        if lower.ends_with(".ysm") {
            input.has_ysm = true;
        } else if lower.ends_with(".geo.json") {
            input.geo_files.push((rel.clone(), read(rel)));
        } else if lower.ends_with(".animation.json") {
            input.anim_files.push((rel.clone(), read(rel)));
        } else if lower.ends_with(".png") {
            input.png_files.push((rel.clone(), read(rel)));
        } else if lower.ends_with(".png.b64") {
            // The fixture carries its texture as base64 text, so
            // the tree holds no binary file; the decoded bytes are
            // the pack's PNG under its real name, unchanged.
            let name = rel.strip_suffix(".b64").unwrap_or(rel).to_owned();
            let text = std::fs::read_to_string(dir.join(rel)).unwrap();
            input.png_files.push((name, base64_decode(&text)));
        } else if rel == "ysm.json" {
            input.ysm_json = Some(read(rel));
        }
    }
    input
}

#[test]
fn the_sample_pack_parses_to_the_known_model() {
    let parsed = parse_pack(&input_from(&sample_pack_dir())).expect("the sample pack parses");
    let model = &parsed.model;
    assert_eq!(model.geometry_id, "geometry.ysm_sample");
    assert_eq!(model.bones.len(), 7);
    let cubes: usize = model.bones.iter().map(|b| b.cubes.len()).sum();
    assert_eq!(cubes, 6);
    let mut states: Vec<&str> = model.anims.iter().map(|a| a.state.as_str()).collect();
    states.sort();
    assert_eq!(states, ["idle", "run", "sneak", "walk"]);
    // The one unsupported Molang expression in the pack (a `math.sin`
    // in the idle clip) is the only warning, as the converter reports.
    assert_eq!(parsed.warnings.len(), 1, "warnings: {:?}", parsed.warnings);
    assert!(parsed.warnings[0].contains("math.sin"));
    assert_eq!(parsed.texture_name.as_deref(), Some("textures/model.png"));
    assert_eq!(parsed.meta_name.as_deref(), Some("YSM Sample Humanoid"));
}

#[test]
fn an_encrypted_ysm_file_in_the_pack_is_refused() {
    let mut input = input_from(&sample_pack_dir());
    input.has_ysm = true;
    let err = match parse_pack(&input) {
        Ok(_) => panic!("a pack carrying a .ysm is refused"),
        Err(e) => e,
    };
    assert!(err.contains("encrypted .ysm"), "error: {err}");
}

#[test]
fn a_pack_without_geometry_is_refused() {
    let input = PackInput {
        ysm_json: None,
        geo_files: Vec::new(),
        anim_files: Vec::new(),
        png_files: Vec::new(),
        has_ysm: false,
    };
    assert!(parse_pack(&input).is_err());
}

/// A two-form pack in miniature: the geometry carries a humanoid
/// root and a fox root, and the `parallel1` clip hides one or the
/// other behind a health gate — the shape real packs switch forms
/// with.
fn two_form_input() -> PackInput {
    let geo = br#"{
        "format_version": "1.12.0",
        "minecraft:geometry": [{
            "description": {"identifier": "geometry.two_form", "texture_width": 16, "texture_height": 16},
            "bones": [
                {"name": "AllBody", "pivot": [0, 0, 0],
                 "cubes": [{"origin": [0, 0, 0], "size": [1, 1, 1], "uv": [0, 0]}]},
                {"name": "FOX", "pivot": [0, 0, 0],
                 "cubes": [{"origin": [0, 0, 0], "size": [1, 1, 1], "uv": [0, 0]}]}
            ]
        }]
    }"#;
    let anim = br#"{
        "format_version": "1.10.0",
        "animations": {
            "parallel1": {
                "loop": true,
                "bones": {
                    "AllBody": {"scale": "(query.health/query.max_health)<0.2?0:1"},
                    "FOX": {"scale": "(query.health/query.max_health)<0.2?1:0"}
                }
            },
            "parallel2": {
                "loop": true,
                "bones": {
                    "AllBody": {"rotation": [0, "ysm.head_yaw/180", 0]}
                }
            }
        }
    }"#;
    PackInput {
        ysm_json: None,
        geo_files: vec![("model.geo.json".to_owned(), geo.to_vec())],
        anim_files: vec![("model.animation.json".to_owned(), anim.to_vec())],
        png_files: Vec::new(),
        has_ysm: false,
    }
}

#[test]
fn a_parallel_health_gate_switches_forms() {
    let parsed = parse_pack(&two_form_input()).expect("the two-form pack parses");
    let gate = parsed
        .model
        .anims
        .iter()
        .find(|a| a.name == "parallel1")
        .expect("the parallel clip is there");
    let full = horizon_ysm::model::AnimCtx {
        health: 20.0,
        max_health: 20.0,
        ..Default::default()
    };
    let (_, _, body) = gate.pose("AllBody", 0.0, &full);
    let (_, _, fox) = gate.pose("FOX", 0.0, &full);
    assert_eq!(body, [1.0, 1.0, 1.0], "full health keeps the humanoid form");
    assert_eq!(fox, [0.0, 0.0, 0.0], "full health hides the fox form");
    let hurt = horizon_ysm::model::AnimCtx {
        health: 3.0,
        max_health: 20.0,
        ..Default::default()
    };
    let (_, _, body) = gate.pose("AllBody", 0.0, &hurt);
    let (_, _, fox) = gate.pose("FOX", 0.0, &hurt);
    assert_eq!(
        body,
        [0.0, 0.0, 0.0],
        "under 20% health hides the humanoid form"
    );
    assert_eq!(fox, [1.0, 1.0, 1.0], "under 20% health keeps the fox form");
}

#[test]
fn a_parallel_head_expression_evaluates() {
    let parsed = parse_pack(&two_form_input()).expect("the two-form pack parses");
    let sway = parsed
        .model
        .anims
        .iter()
        .find(|a| a.name == "parallel2")
        .expect("the parallel clip is there");
    let ctx = horizon_ysm::model::AnimCtx {
        head_yaw: 90.0,
        ..Default::default()
    };
    let (_, rot, _) = sway.pose("AllBody", 0.0, &ctx);
    assert_eq!(rot, [0.0, 0.5, 0.0], "ysm.head_yaw/180 at a 90-degree yaw");
}
