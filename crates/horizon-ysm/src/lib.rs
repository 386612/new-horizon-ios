//! YSM-style custom player models (Horizon layer): the folder-format
//! pack parser and the parsed model, with its animation sampler.
//!
//! A pack is the unencrypted folder form of a Yes Steve Model model:
//! `ysm.json` (optional), one or more Bedrock geometry files
//! (`*.geo.json`, format 1.12.0+), Bedrock animation files
//! (`*.animation.json`, format 1.8.0+) and PNG textures. Encrypted
//! `.ysm` files are refused: they are not folder-format packs.
//!
//! This crate holds data and parsing only — no engine or game types.
//! The drawing glue lives in `horizon-client`
//! (`game/interface/ysm/`), behind the `horizon-extras` feature and a
//! settings toggle that is off by default.

pub mod model;
pub mod pack;

pub use model::{AnimCtx, DynAnim, DynModel};
pub use pack::{PackInput, ParsedPack, parse_pack};
