//! The parsed model: Bedrock geometry and animations as owned data
//! (`DynModel`), plus the animation sampler. All geometry values are
//! in Bedrock pixels (16 per block), in Bedrock's own frame (y up,
//! pivots absolute); converting to the engine's model space is the
//! drawing glue's job, so these types stay engine-free.

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Query {
    /// `query.anim_time`: seconds into the current animation.
    AnimTime,
    /// `query.life_time`: seconds the entity has lived.
    LifeTime,
    /// `query.modified_distance_moved`: blocks moved (approx.).
    DistMoved,
}

/// One keyframe component after Molang reduction by the parser.
#[derive(Clone, Debug, PartialEq)]
pub enum KeyVal {
    C(f32),
    Q(Query, f32, f32), // scale * query + offset
    /// A general expression the affine reduction could not hold
    /// (comparisons, ternaries, the health and head queries the
    /// parallel clips gate on).
    Expr(Expr),
}

/// A Molang expression tree: the subset the pack parser accepts
/// beyond the affine forms — arithmetic, comparisons (1.0 / 0.0),
/// and ternaries over the animation context's values.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Num(f32),
    AnimTime,
    LifeTime,
    DistMoved,
    Health,
    MaxHealth,
    HeadYaw,
    HeadPitch,
    CloseEyes,
    Neg(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

impl Expr {
    pub fn eval(&self, ctx: &AnimCtx) -> f32 {
        match self {
            Expr::Num(v) => *v,
            Expr::AnimTime => ctx.anim_time,
            Expr::LifeTime => ctx.life_time,
            Expr::DistMoved => ctx.dist_moved,
            Expr::Health => ctx.health,
            Expr::MaxHealth => ctx.max_health,
            Expr::HeadYaw => ctx.head_yaw,
            Expr::HeadPitch => ctx.head_pitch,
            Expr::CloseEyes => ctx.close_eyes,
            Expr::Neg(e) => -e.eval(ctx),
            Expr::Bin(op, a, b) => {
                let (a, b) = (a.eval(ctx), b.eval(ctx));
                match op {
                    BinOp::Add => a + b,
                    BinOp::Sub => a - b,
                    BinOp::Mul => a * b,
                    BinOp::Div => a / b,
                    BinOp::Mod => a % b,
                    BinOp::Lt => f32::from(a < b),
                    BinOp::Le => f32::from(a <= b),
                    BinOp::Gt => f32::from(a > b),
                    BinOp::Ge => f32::from(a >= b),
                    BinOp::Eq => f32::from(a == b),
                    BinOp::Ne => f32::from(a != b),
                }
            }
            Expr::Ternary(cond, then, els) => {
                if cond.eval(ctx) != 0.0 {
                    then.eval(ctx)
                } else {
                    els.eval(ctx)
                }
            }
        }
    }
}

/// Animation clock values the Molang subset reads.
#[derive(Clone, Copy)]
pub struct AnimCtx {
    pub anim_time: f32,
    pub life_time: f32,
    pub dist_moved: f32,
    /// The wearer's current and maximum health (`query.health`,
    /// `query.max_health`); parallel clips gate form switches on
    /// their ratio.
    pub health: f32,
    pub max_health: f32,
    /// The wearer's look angles in degrees (`ysm.head_yaw`,
    /// `ysm.head_pitch`).
    pub head_yaw: f32,
    pub head_pitch: f32,
    /// 1.0 while the wearer's eyes are closed (`ysm.is_close_eyes`).
    pub close_eyes: f32,
}

impl Default for AnimCtx {
    /// Full health and a level gaze: the state a freshly drawn
    /// wearer is in, and the safe reading of every gate.
    fn default() -> Self {
        Self {
            anim_time: 0.0,
            life_time: 0.0,
            dist_moved: 0.0,
            health: 1.0,
            max_health: 1.0,
            head_yaw: 0.0,
            head_pitch: 0.0,
            close_eyes: 0.0,
        }
    }
}

impl KeyVal {
    pub fn eval(&self, ctx: &AnimCtx) -> f32 {
        match self {
            KeyVal::C(v) => *v,
            KeyVal::Q(q, scale, offset) => {
                let base = match q {
                    Query::AnimTime => ctx.anim_time,
                    Query::LifeTime => ctx.life_time,
                    Query::DistMoved => ctx.dist_moved,
                };
                *scale * base + *offset
            }
            KeyVal::Expr(e) => {
                let v = e.eval(ctx);
                // A gate over a missing value (a zero max health in
                // a hand-built context) must not poison the pose.
                if v.is_nan() { 0.0 } else { v }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Key {
    pub t: f32,
    pub v: [KeyVal; 3],
    pub catmullrom: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct FaceUv {
    pub uv: [f32; 2],
    pub uv_size: [f32; 2],
}

/// Sample one channel at time `t`, returning the interpolated value.
/// Linear between keys; Catmull-Rom when the segment's first key asks
/// for it (Bedrock's `lerp_mode: "catmullrom"`).
pub fn sample_channel(keys: &[Key], t: f32, ctx: &AnimCtx) -> [f32; 3] {
    if keys.is_empty() {
        return [0.0; 3];
    }
    if keys.len() == 1 || t <= keys[0].t {
        return eval_key(&keys[0], ctx);
    }
    let last = keys.len() - 1;
    if t >= keys[last].t {
        return eval_key(&keys[last], ctx);
    }
    let mut i = 0;
    while i < last && keys[i + 1].t <= t {
        i += 1;
    }
    let a = &keys[i];
    let b = &keys[i + 1];
    let span = (b.t - a.t).max(f32::EPSILON);
    let f = (t - a.t) / span;
    let va = eval_key(a, ctx);
    let vb = eval_key(b, ctx);
    if a.catmullrom {
        let p0 = if i == 0 {
            va
        } else {
            eval_key(&keys[i - 1], ctx)
        };
        let p3 = if i + 2 <= last {
            eval_key(&keys[i + 2], ctx)
        } else {
            vb
        };
        let mut out = [0.0; 3];
        for c in 0..3 {
            out[c] = catmull_rom(p0[c], va[c], vb[c], p3[c], f);
        }
        out
    } else {
        [
            va[0] + (vb[0] - va[0]) * f,
            va[1] + (vb[1] - va[1]) * f,
            va[2] + (vb[2] - va[2]) * f,
        ]
    }
}

fn eval_key(key: &Key, ctx: &AnimCtx) -> [f32; 3] {
    [key.v[0].eval(ctx), key.v[1].eval(ctx), key.v[2].eval(ctx)]
}

fn catmull_rom(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1)
        + (-p0 + p2) * t
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

// ---------------------------------------------------------------------
// Dynamic (runtime-loaded) model: owned (`String` / `Vec`) shapes
// produced by the pack parser (`pack.rs`).

#[derive(Clone, Debug)]
pub enum DynCubeUv {
    Single([f32; 2]),
    Faces([Option<FaceUv>; 6]), // north, east, south, west, up, down
}

#[derive(Clone, Debug)]
pub struct DynCube {
    pub origin: [f32; 3],
    pub size: [f32; 3],
    pub uv: DynCubeUv,
    pub pivot: [f32; 3],
    pub rotation: [f32; 3],
    pub inflate: f32,
}

#[derive(Clone, Debug)]
pub struct DynBone {
    pub name: String,
    pub parent: i32, // index into DynModel::bones, -1 for a root bone
    pub pivot: [f32; 3],
    pub rotation: [f32; 3], // bind-pose rotation, degrees
    pub cubes: Vec<DynCube>,
}

#[derive(Clone, Debug)]
pub struct DynTrack {
    pub bone: String,
    pub rot: Vec<Key>,
    pub pos: Vec<Key>,
    pub scale: Vec<Key>,
}

#[derive(Clone, Debug)]
pub struct DynAnim {
    pub state: String, // idle / walk / run / sneak / swim / fall / jump / extra
    pub name: String,
    pub looped: bool,
    pub hold: bool,
    pub length: f32,
    pub tracks: Vec<DynTrack>,
}

#[derive(Clone, Debug)]
pub struct DynModel {
    pub geometry_id: String,
    pub texture_width: f32,
    pub texture_height: f32,
    pub bones: Vec<DynBone>,
    pub anims: Vec<DynAnim>,
}

impl DynAnim {
    /// The clip's pose for `bone` at time `t`: (position offset,
    /// rotation in degrees, scale). Channels the clip does not
    /// animate contribute zeroes / ones, so the caller can add the
    /// bind pose itself.
    pub fn pose(&self, bone: &str, t: f32, ctx: &AnimCtx) -> ([f32; 3], [f32; 3], [f32; 3]) {
        for track in &self.tracks {
            if track.bone == bone {
                let pos = if track.pos.is_empty() {
                    [0.0; 3]
                } else {
                    sample_channel(&track.pos, t, ctx)
                };
                let rot = if track.rot.is_empty() {
                    [0.0; 3]
                } else {
                    sample_channel(&track.rot, t, ctx)
                };
                let scale = if track.scale.is_empty() {
                    [1.0; 3]
                } else {
                    sample_channel(&track.scale, t, ctx)
                };
                return (pos, rot, scale);
            }
        }
        ([0.0; 3], [0.0; 3], [1.0; 3])
    }

    /// Map a clip-local time for this clip's loop mode.
    pub fn local_time(&self, time: f32) -> f32 {
        if self.length <= 0.0 {
            return 0.0;
        }
        if self.looped {
            time.rem_euclid(self.length)
        } else {
            time.min(self.length)
        }
    }
}
