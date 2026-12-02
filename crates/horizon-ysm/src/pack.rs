//! Parser for an unencrypted YSM folder-format pack.
//!
//! This carries the parsing semantics first written for the YSM
//! loader prototype's converter (`ysm2hmod.py`) and its Rust runtime
//! port: same geometry/animation subset, same Molang reduction, same
//! animation-name → state mapping, same refusal of encrypted `.ysm`
//! files. It produces the dynamic model (`DynModel`) from raw file
//! bytes, so a pack dropped into the game's `ysm-models/` folder
//! works without a rebuild.
//!
//! Pure `std` + `serde_json`: no game types, so the same code is
//! exercised by this crate's golden tests on the host.

use serde_json::Value;

use crate::model::{
    BinOp, DynAnim, DynBone, DynCube, DynCubeUv, DynModel, DynTrack, Expr, FaceUv, Key, KeyVal,
    Query,
};

/// The files of one candidate pack, already collected (and sorted by
/// relative path) by the caller from the data folder.
pub struct PackInput {
    /// Contents of `ysm.json` at the pack root, if present.
    pub ysm_json: Option<Vec<u8>>,
    /// `(relative path, bytes)` for every `*.geo.json`, sorted by path.
    pub geo_files: Vec<(String, Vec<u8>)>,
    /// `(relative path, bytes)` for every `*.animation.json`, sorted.
    pub anim_files: Vec<(String, Vec<u8>)>,
    /// `(relative path, bytes)` for every `*.png`, sorted by path.
    pub png_files: Vec<(String, Vec<u8>)>,
    /// An encrypted `.ysm` file was seen inside the pack.
    pub has_ysm: bool,
}

/// A successfully parsed pack.
pub struct ParsedPack {
    pub model: DynModel,
    /// The chosen texture's bytes (the first PNG, sorted by path).
    pub texture_png: Option<Vec<u8>>,
    /// The chosen texture's relative path inside the pack.
    pub texture_name: Option<String>,
    /// `meta.name` (or top-level `name`) from `ysm.json`, when present.
    pub meta_name: Option<String>,
    /// Non-fatal problems, mirroring the converter's warnings.
    pub warnings: Vec<String>,
}

const SUPPORTED_GEO: (i64, i64, i64) = (1, 12, 0);
const SUPPORTED_ANIM: (i64, i64, i64) = (1, 8, 0);

/// (keyword, state) in the converter's priority order.
const STATE_KEYWORDS: &[(&str, &str)] = &[
    ("sneak", "sneak"),
    ("crouch", "sneak"),
    ("swim", "swim"),
    ("run", "run"),
    ("sprint", "run"),
    ("walk", "walk"),
    ("fall", "fall"),
    ("jump", "jump"),
    ("idle", "idle"),
    ("stand", "idle"),
    ("default", "idle"),
];

fn parse_version(text: &str) -> (i64, i64, i64) {
    let mut parts = text.split('.').map(|p| p.parse::<i64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn version_of(data: &Value) -> (i64, i64, i64) {
    match data.get("format_version") {
        Some(Value::String(s)) => parse_version(s),
        Some(Value::Number(n)) => (n.as_i64().unwrap_or(0), 0, 0),
        _ => (0, 0, 0),
    }
}

fn as_f32(v: &Value) -> Option<f32> {
    v.as_f64().map(|n| n as f32)
}

// ---------------------------------------------------------------- Molang

/// The converter's `molang_to_keyval`: a component becomes a constant,
/// a linear form of one supported query, or a general expression
/// over the supported queries; anything else becomes 0 with a
/// warning.
fn molang_to_keyval(expr: &Value, ctx: &str, warnings: &mut Vec<String>) -> KeyVal {
    if let Some(n) = as_f32(expr) {
        return KeyVal::C(n);
    }
    let s = match expr.as_str() {
        Some(s) => s.trim(),
        None => {
            warnings.push(format!("{ctx}: unsupported value {expr}; using 0"));
            return KeyVal::C(0.0);
        }
    };
    if let Ok(n) = s.parse::<f32>() {
        return KeyVal::C(n);
    }
    const QUERIES: [(&str, Query); 3] = [
        ("query.anim_time", Query::AnimTime),
        ("query.life_time", Query::LifeTime),
        ("query.modified_distance_moved", Query::DistMoved),
    ];
    for (qname, qtag) in QUERIES {
        if s.contains(qname) {
            let rest = s.replace(qname, " Q ").replace(['(', ')'], " ");
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            let mut scale = 1.0f32;
            let mut offset = 0.0f32;
            let mut ok = true;
            match tokens.iter().position(|t| *t == "Q") {
                Some(i) => {
                    let left = &tokens[..i];
                    let mut right = &tokens[i + 1..];
                    if !left.is_empty() {
                        if left.len() == 2 && left[1] == "*" {
                            match left[0].parse::<f32>() {
                                Ok(k) => scale = k,
                                Err(_) => ok = false,
                            }
                        } else {
                            ok = false;
                        }
                    }
                    while ok && !right.is_empty() {
                        let op = right[0];
                        if right.len() < 2 {
                            ok = false;
                            break;
                        }
                        let operand: Result<f32, _> = right[1].parse();
                        match (op, operand) {
                            ("*", Ok(k)) => scale *= k,
                            ("/", Ok(k)) => scale /= k,
                            ("+", Ok(k)) => offset += k,
                            ("-", Ok(k)) => offset -= k,
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                        right = &right[2..];
                    }
                }
                None => ok = false,
            }
            if ok {
                return KeyVal::Q(qtag, scale, offset);
            }
        }
    }
    if let Some(expr) = parse_molang_expr(s) {
        return KeyVal::Expr(expr);
    }
    warnings.push(format!(
        "{ctx}: molang {s:?} is outside the supported subset; using 0"
    ));
    KeyVal::C(0.0)
}

/// Parse the Molang subset beyond the affine forms into an
/// expression tree: numbers, the clock / health / head queries,
/// `+ - * / %`, comparisons, unary minus and ternaries — what the
/// format's parallel clips gate and sway on. Anything else (calls,
/// variables, other queries) is rejected, and the caller falls back
/// to 0 with a warning, as before.
fn parse_molang_expr(s: &str) -> Option<Expr> {
    let mut parser = ExprParser {
        bytes: s.as_bytes(),
        pos: 0,
    };
    let expr = parser.ternary().ok()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return None;
    }
    Some(expr)
}

struct ExprParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl ExprParser<'_> {
    fn skip_ws(&mut self) {
        while self
            .bytes
            .get(self.pos)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn eat(&mut self, b: u8) -> bool {
        if self.peek() == Some(b) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_str(&mut self, s: &str) -> bool {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(s.as_bytes()) {
            self.pos += s.len();
            true
        } else {
            false
        }
    }

    fn ternary(&mut self) -> Result<Expr, ()> {
        let cond = self.comparison()?;
        if self.eat(b'?') {
            let then = self.ternary()?;
            if !self.eat(b':') {
                return Err(());
            }
            let els = self.ternary()?;
            return Ok(Expr::Ternary(Box::new(cond), Box::new(then), Box::new(els)));
        }
        Ok(cond)
    }

    fn comparison(&mut self) -> Result<Expr, ()> {
        let mut left = self.additive()?;
        loop {
            let op = if self.eat_str("<=") {
                BinOp::Le
            } else if self.eat_str(">=") {
                BinOp::Ge
            } else if self.eat_str("==") {
                BinOp::Eq
            } else if self.eat_str("!=") {
                BinOp::Ne
            } else if self.eat(b'<') {
                BinOp::Lt
            } else if self.eat(b'>') {
                BinOp::Gt
            } else {
                break;
            };
            let right = self.additive()?;
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<Expr, ()> {
        let mut left = self.multiplicative()?;
        loop {
            let op = if self.eat(b'+') {
                BinOp::Add
            } else if self.eat(b'-') {
                BinOp::Sub
            } else {
                break;
            };
            let right = self.multiplicative()?;
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn multiplicative(&mut self) -> Result<Expr, ()> {
        let mut left = self.unary()?;
        loop {
            let op = if self.eat(b'*') {
                BinOp::Mul
            } else if self.eat(b'/') {
                BinOp::Div
            } else if self.eat(b'%') {
                BinOp::Mod
            } else {
                break;
            };
            let right = self.unary()?;
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, ()> {
        if self.eat(b'-') {
            return Ok(Expr::Neg(Box::new(self.unary()?)));
        }
        if self.eat(b'+') {
            return self.unary();
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, ()> {
        match self.peek() {
            Some(b'(') => {
                self.pos += 1;
                let expr = self.ternary()?;
                if !self.eat(b')') {
                    return Err(());
                }
                Ok(expr)
            }
            Some(c) if c.is_ascii_digit() || c == b'.' => {
                let start = self.pos;
                while self
                    .bytes
                    .get(self.pos)
                    .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
                {
                    self.pos += 1;
                }
                std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| ())?
                    .parse::<f32>()
                    .map(Expr::Num)
                    .map_err(|_| ())
            }
            Some(c) if c.is_ascii_alphabetic() || c == b'_' => {
                let start = self.pos;
                while self
                    .bytes
                    .get(self.pos)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'.')
                {
                    self.pos += 1;
                }
                let name = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| ())?;
                match name.to_lowercase().as_str() {
                    "query.anim_time" => Ok(Expr::AnimTime),
                    "query.life_time" => Ok(Expr::LifeTime),
                    "query.modified_distance_moved" => Ok(Expr::DistMoved),
                    "query.health" => Ok(Expr::Health),
                    "query.max_health" => Ok(Expr::MaxHealth),
                    "ysm.head_yaw" => Ok(Expr::HeadYaw),
                    "ysm.head_pitch" => Ok(Expr::HeadPitch),
                    "ysm.is_close_eyes" => Ok(Expr::CloseEyes),
                    _ => Err(()),
                }
            }
            _ => Err(()),
        }
    }
}

fn vec3(value: &Value, ctx: &str, warnings: &mut Vec<String>) -> [KeyVal; 3] {
    if let Some(n) = as_f32(value) {
        return [KeyVal::C(n), KeyVal::C(n), KeyVal::C(n)];
    }
    if let Some(list) = value.as_array()
        && list.len() == 3
    {
        return [
            molang_to_keyval(&list[0], ctx, warnings),
            molang_to_keyval(&list[1], ctx, warnings),
            molang_to_keyval(&list[2], ctx, warnings),
        ];
    }
    if value.is_string() {
        // A lone expression is the uniform value of all three
        // components — how a scale gate is written.
        let component = molang_to_keyval(value, ctx, warnings);
        return [component.clone(), component.clone(), component];
    }
    warnings.push(format!(
        "{ctx}: expected a 3-component value, got {value}; using 0"
    ));
    [KeyVal::C(0.0), KeyVal::C(0.0), KeyVal::C(0.0)]
}

fn plain_vec3(value: Option<&Value>, default: [f32; 3]) -> [f32; 3] {
    match value {
        Some(Value::Array(list)) if list.len() == 3 => [
            as_f32(&list[0]).unwrap_or(0.0),
            as_f32(&list[1]).unwrap_or(0.0),
            as_f32(&list[2]).unwrap_or(0.0),
        ],
        Some(v) => match as_f32(v) {
            Some(n) => [n; 3],
            None => default,
        },
        None => default,
    }
}

// ---------------------------------------------------------------- geometry

fn load_geometry(data: &Value, path: &str, warnings: &mut Vec<String>) -> Result<DynModel, String> {
    let fv = version_of(data);
    if fv < SUPPORTED_GEO {
        warnings.push(format!(
            "{path}: geometry format_version is older than 1.12.0; results may differ"
        ));
    }
    let geos = data
        .get("minecraft:geometry")
        .and_then(Value::as_array)
        .filter(|g| !g.is_empty())
        .ok_or_else(|| format!("{path}: no minecraft:geometry entry"))?;
    let geo = &geos[0];
    let desc = geo.get("description");
    let identifier = desc
        .and_then(|d| d.get("identifier"))
        .and_then(Value::as_str)
        .unwrap_or("geometry.unknown")
        .to_owned();
    let texture_width = desc
        .and_then(|d| d.get("texture_width"))
        .and_then(as_f32)
        .unwrap_or(64.0);
    let texture_height = desc
        .and_then(|d| d.get("texture_height"))
        .and_then(as_f32)
        .unwrap_or(64.0);

    let raw_bones = geo
        .get("bones")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Parent indices resolve by name over the whole bone list, as the
    // converter's index map does.
    let index: std::collections::HashMap<&str, i32> = raw_bones
        .iter()
        .enumerate()
        .filter_map(|(i, b)| b.get("name").and_then(Value::as_str).map(|n| (n, i as i32)))
        .collect();

    let mut bones = Vec::new();
    for bone in &raw_bones {
        let name = bone
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let parent = bone
            .get("parent")
            .and_then(Value::as_str)
            .and_then(|p| index.get(p).copied())
            .unwrap_or(-1);
        let pivot = plain_vec3(bone.get("pivot"), [0.0; 3]);
        let rotation = plain_vec3(bone.get("rotation"), [0.0; 3]);
        let mut cubes = Vec::new();
        if let Some(raw_cubes) = bone.get("cubes").and_then(Value::as_array) {
            for cube in raw_cubes {
                let origin = plain_vec3(cube.get("origin"), [0.0; 3]);
                let size = plain_vec3(cube.get("size"), [0.0; 3]);
                let cube_pivot = if cube.get("pivot").is_some() {
                    plain_vec3(cube.get("pivot"), [0.0; 3])
                } else {
                    pivot
                };
                let cube_rotation = if cube.get("rotation").is_some() {
                    plain_vec3(cube.get("rotation"), [0.0; 3])
                } else {
                    [0.0; 3]
                };
                let inflate = cube.get("inflate").and_then(as_f32).unwrap_or(0.0);
                let uv = parse_cube_uv(cube.get("uv"), size);
                cubes.push(DynCube {
                    origin,
                    size,
                    uv,
                    pivot: cube_pivot,
                    rotation: cube_rotation,
                    inflate,
                });
            }
        }
        bones.push(DynBone {
            name,
            parent,
            pivot,
            rotation,
            cubes,
        });
    }

    Ok(DynModel {
        geometry_id: identifier,
        texture_width,
        texture_height,
        bones,
        anims: Vec::new(),
    })
}

fn parse_cube_uv(uv: Option<&Value>, size: [f32; 3]) -> DynCubeUv {
    match uv {
        Some(Value::Object(faces)) => {
            let mut out: [Option<FaceUv>; 6] = [None; 6];
            for (i, face) in ["north", "east", "south", "west", "up", "down"]
                .iter()
                .enumerate()
            {
                if let Some(f) = faces.get(*face)
                    && let Some(fuv) = f.get("uv").and_then(Value::as_array)
                {
                    let fu = fuv.first().and_then(as_f32).unwrap_or(0.0);
                    let fv = fuv.get(1).and_then(as_f32).unwrap_or(0.0);
                    let (su, sv) = match f.get("uv_size").and_then(Value::as_array) {
                        Some(s) => (
                            s.first().and_then(as_f32).unwrap_or(0.0),
                            s.get(1).and_then(as_f32).unwrap_or(0.0),
                        ),
                        // The converter defaults a missing uv_size
                        // to the cube size's first two components.
                        None => (size[0], size[1]),
                    };
                    out[i] = Some(FaceUv {
                        uv: [fu, fv],
                        uv_size: [su, sv],
                    });
                }
            }
            DynCubeUv::Faces(out)
        }
        Some(Value::Array(list)) if list.len() == 2 => DynCubeUv::Single([
            as_f32(&list[0]).unwrap_or(0.0),
            as_f32(&list[1]).unwrap_or(0.0),
        ]),
        _ => DynCubeUv::Single([0.0, 0.0]),
    }
}

// ---------------------------------------------------------------- animation

fn parse_channel(raw: &Value, ctx: &str, warnings: &mut Vec<String>) -> Vec<Key> {
    // A constant channel: a number, string or [x, y, z] array.
    if raw.is_number() || raw.is_string() || raw.is_array() {
        return vec![Key {
            t: 0.0,
            v: vec3(raw, ctx, warnings),
            catmullrom: false,
        }];
    }
    let mut keys = Vec::new();
    if let Some(obj) = raw.as_object() {
        let mut entries: Vec<(f32, &Value)> = Vec::new();
        for (tstr, kf) in obj {
            match tstr.parse::<f32>() {
                Ok(t) => entries.push((t, kf)),
                Err(_) => warnings.push(format!("{ctx}: bad keyframe time {tstr:?}; skipped")),
            }
        }
        entries.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        for (t, kf) in entries {
            let (val, catmullrom) = match kf.as_object() {
                Some(kfo) => {
                    let catmull =
                        kfo.get("lerp_mode").and_then(Value::as_str) == Some("catmullrom");
                    let val = kfo
                        .get("post")
                        .filter(|v| !v.is_null())
                        .or_else(|| kfo.get("pre").filter(|v| !v.is_null()));
                    match val {
                        Some(v) => (v.clone(), catmull),
                        None => {
                            warnings.push(format!("{ctx}@{t}: keyframe without post/pre; using 0"));
                            (
                                Value::Array(vec![Value::from(0), Value::from(0), Value::from(0)]),
                                catmull,
                            )
                        }
                    }
                }
                None => (kf.clone(), false),
            };
            keys.push(Key {
                t,
                v: vec3(&val, &format!("{ctx}@{t}"), warnings),
                catmullrom,
            });
        }
    }
    keys
}

fn load_animations(data: &Value, path: &str, warnings: &mut Vec<String>) -> Vec<DynAnim> {
    let fv = version_of(data);
    if fv < SUPPORTED_ANIM {
        warnings.push(format!(
            "{path}: animation format_version is older than 1.8.0; results may differ"
        ));
    }
    let mut out = Vec::new();
    let Some(anims) = data.get("animations").and_then(Value::as_object) else {
        return out;
    };
    for (name, anim) in anims {
        let loop_v = anim.get("loop");
        let looped = matches!(loop_v, Some(Value::Bool(true)));
        let hold = matches!(loop_v, Some(Value::String(s)) if s == "hold_on_last_frame");
        let mut tracks = Vec::new();
        if let Some(bones) = anim.get("bones").and_then(Value::as_object) {
            for (bone_name, channels) in bones {
                let mut track = DynTrack {
                    bone: bone_name.clone(),
                    rot: Vec::new(),
                    pos: Vec::new(),
                    scale: Vec::new(),
                };
                for (channel, slot) in [
                    ("rotation", &mut track.rot),
                    ("position", &mut track.pos),
                    ("scale", &mut track.scale),
                ] {
                    if let Some(raw) = channels.get(channel) {
                        *slot =
                            parse_channel(raw, &format!("{name}:{bone_name}.{channel}"), warnings);
                    }
                }
                tracks.push(track);
            }
        }
        let mut length = anim.get("animation_length").and_then(as_f32).unwrap_or(0.0);
        if length <= 0.0 && !tracks.is_empty() {
            // The converter derives the length from the last keyframe
            // when the file declares none.
            length = tracks
                .iter()
                .flat_map(|tr| tr.rot.iter().chain(tr.pos.iter()).chain(tr.scale.iter()))
                .map(|k| k.t)
                .fold(0.0f32, f32::max);
        }
        out.push(DynAnim {
            state: state_for(name),
            name: name.clone(),
            looped,
            hold,
            length,
            tracks,
        });
    }
    out
}

/// The converter's animation-name → state mapping.
pub fn state_for(anim_name: &str) -> String {
    let short = anim_name
        .rsplit('.')
        .next()
        .unwrap_or(anim_name)
        .rsplit(':')
        .next()
        .unwrap_or(anim_name)
        .to_lowercase();
    for (kw, state) in STATE_KEYWORDS {
        if short.contains(kw) {
            return (*state).to_owned();
        }
    }
    "extra".to_owned()
}

// ---------------------------------------------------------------- entry

/// Parse one collected pack. Mirrors the converter's refusals: an
/// encrypted `.ysm` inside the pack, or no geometry at all, is an
/// error (the caller then falls back to vanilla rendering).
pub fn parse_pack(input: &PackInput) -> Result<ParsedPack, String> {
    if input.has_ysm {
        return Err(
            "encrypted .ysm file found in the pack; only the unencrypted folder format is supported"
                .to_owned(),
        );
    }
    if input.geo_files.is_empty() {
        return Err("no *.geo.json geometry found in pack".to_owned());
    }
    let mut warnings = Vec::new();

    let meta_name = input.ysm_json.as_ref().and_then(|bytes| {
        let v: Value = serde_json::from_slice(bytes).ok()?;
        let meta = v.get("meta").unwrap_or(&v);
        meta.get("name").and_then(Value::as_str).map(str::to_owned)
    });

    let (geo_path, geo_bytes) = &input.geo_files[0];
    if input.geo_files.len() > 1 {
        warnings.push(format!("multiple geometries found; using {geo_path}"));
    }
    let geo_json: Value =
        serde_json::from_slice(geo_bytes).map_err(|e| format!("{geo_path}: invalid JSON: {e}"))?;
    let mut model = load_geometry(&geo_json, geo_path, &mut warnings)?;

    for (anim_path, anim_bytes) in &input.anim_files {
        match serde_json::from_slice::<Value>(anim_bytes) {
            Ok(v) => model
                .anims
                .extend(load_animations(&v, anim_path, &mut warnings)),
            Err(e) => warnings.push(format!("{anim_path}: invalid JSON: {e}; skipped")),
        }
    }
    if model.anims.is_empty() {
        warnings.push("no animations found; the model will use its bind pose".to_owned());
    }

    let (texture_png, texture_name) = match input.png_files.first() {
        Some((name, bytes)) => (Some(bytes.clone()), Some(name.clone())),
        None => (None, None),
    };

    Ok(ParsedPack {
        model,
        texture_png,
        texture_name,
        meta_name,
        warnings,
    })
}
