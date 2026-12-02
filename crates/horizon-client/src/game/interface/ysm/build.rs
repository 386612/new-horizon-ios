//! Turning a parsed pack (`horizon_ysm::DynModel`, Bedrock space)
//! into the engine's model tree (`mobs::Part`, engine model space),
//! and the pack texture into RGBA at its own resolution.
//!
//! The frame conversion lives only here. Bedrock space: y up, pivots
//! absolute, the feet at y = 0. Engine model space (what
//! `mobs::render_model` draws under `render::base_transform`): y down,
//! its origin 24 units above the feet, part poses relative to the
//! parent part's pivot, polygon vertices relative to the part's own
//! pivot. The frames differ by the proper rotation
//! `(x, y, z) -> (-x, -y, z)` (plus the 24-unit shift for absolute
//! points), so positions map by [`conv_point`]/[`conv_offset`] and
//! rotations by [`conv_rot`]; the model is never mirrored. Whether
//! the signs match what a player sees is only settled on a device
//! (the design's open question): if the model comes out turned or
//! handed, the fix is in these three functions.

use horizon_client::mobs::{Part, Polygon};
use horizon_ysm::model::{DynCube, DynCubeUv, DynModel};
use std::collections::HashMap;

/// Model-space y of a point at Bedrock height 0 (the feet).
const FEET_Y: f32 = 24.0;

/// An absolute Bedrock point in model space.
pub(super) fn conv_point(p: [f32; 3]) -> [f32; 3] {
    [-p[0], FEET_Y - p[1], p[2]]
}

/// A Bedrock offset (a pivot difference, an animation translation).
pub(super) fn conv_offset(p: [f32; 3]) -> [f32; 3] {
    [-p[0], -p[1], p[2]]
}

/// A Bedrock rotation, degrees, in model space, degrees.
pub(super) fn conv_rot(p: [f32; 3]) -> [f32; 3] {
    [-p[0], -p[1], p[2]]
}

/// The model as a part tree under a nameless root, and each bone's
/// bind pose by name (what the frame's pose callback starts from).
pub(super) fn build(model: &DynModel) -> (Part, HashMap<String, [f32; 9]>) {
    let mut bind = HashMap::new();
    let mut root = Part {
        name: String::new(),
        pose: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
        polygons: Vec::new(),
        children: Vec::new(),
    };
    for (i, bone) in model.bones.iter().enumerate() {
        if bone.parent < 0 {
            root.children
                .push(build_bone(model, i, [0.0; 3], &mut bind));
        }
    }
    (root, bind)
}

fn build_bone(
    model: &DynModel,
    index: usize,
    parent_pivot: [f32; 3],
    bind: &mut HashMap<String, [f32; 9]>,
) -> Part {
    let bone = &model.bones[index];
    let pivot = conv_point(bone.pivot);
    let rot = conv_rot(bone.rotation);
    let pose = [
        pivot[0] - parent_pivot[0],
        pivot[1] - parent_pivot[1],
        pivot[2] - parent_pivot[2],
        rot[0].to_radians(),
        rot[1].to_radians(),
        rot[2].to_radians(),
        1.0,
        1.0,
        1.0,
    ];
    bind.insert(bone.name.clone(), pose);
    let mut part = Part {
        name: bone.name.clone(),
        pose,
        polygons: bone
            .cubes
            .iter()
            .flat_map(|c| cube_polygons(c, model, pivot))
            .collect(),
        children: Vec::new(),
    };
    for (i, child) in model.bones.iter().enumerate() {
        if child.parent == index as i32 {
            part.children.push(build_bone(model, i, pivot, bind));
        }
    }
    part
}

/// One cube's six faces as polygons in the bone's local space (cube
/// rotations are baked into the corners: a `Part`'s polygons are
/// static). Face corner orders follow `horizon_cosmetics`' box faces,
/// the engine's own example of this space; each vertex's UV is its
/// corner of the face's texture rectangle, v down the texture.
fn cube_polygons(cube: &DynCube, model: &DynModel, bone_pivot: [f32; 3]) -> Vec<Polygon> {
    let g = cube.inflate;
    let (bx0, by0, bz0) = (cube.origin[0] - g, cube.origin[1] - g, cube.origin[2] - g);
    let (bx1, by1, bz1) = (
        cube.origin[0] + cube.size[0] + g,
        cube.origin[1] + cube.size[1] + g,
        cube.origin[2] + cube.size[2] + g,
    );
    // The cube in model space: x and y flip, z keeps its direction.
    let (x0, x1) = (-bx1, -bx0);
    let (y0, y1) = (FEET_Y - by1, FEET_Y - by0);
    let (z0, z1) = (bz0, bz1);

    // The faces in Bedrock's terms (its per-face UV names), in the
    // order their polygons are emitted: up, down, east, west, north,
    // south. After the frame flip, Bedrock's east face lies at model
    // -x and its west face at model +x; up is the model -y face.
    let (w, h, d) = (cube.size[0], cube.size[1], cube.size[2]);
    let rects: [Option<[f32; 4]>; 6] = match &cube.uv {
        DynCubeUv::Faces(faces) => {
            // Bedrock order: north, east, south, west, up, down.
            let rect = |i: usize| {
                faces[i].map(|f| {
                    [
                        f.uv[0],
                        f.uv[1],
                        f.uv[0] + f.uv_size[0],
                        f.uv[1] + f.uv_size[1],
                    ]
                })
            };
            [rect(4), rect(5), rect(1), rect(3), rect(0), rect(2)]
        }
        DynCubeUv::Single([u, v]) => {
            let (u, v) = (*u, *v);
            [
                Some([u + d, v, u + d + w, v + d]),                 // up
                Some([u + d + w, v, u + d + 2.0 * w, v + d]),       // down
                Some([u + d + w, v + d, u + d + w + d, v + d + h]), // east
                Some([u, v + d, u + d, v + d + h]),                 // west
                Some([u + d, v + d, u + d + w, v + d + h]),         // north
                Some([u + d + w + d, v + d, u + 2.0 * d + 2.0 * w, v + d + h]), // south
            ]
        }
    };
    // (normal, corners) per face, in the same order as `rects`.
    let faces: [([f32; 3], [[f32; 3]; 4]); 6] = [
        (
            [0.0, -1.0, 0.0],
            [[x1, y0, z1], [x0, y0, z1], [x0, y0, z0], [x1, y0, z0]],
        ),
        (
            [0.0, 1.0, 0.0],
            [[x1, y1, z0], [x0, y1, z0], [x0, y1, z1], [x1, y1, z1]],
        ),
        (
            [-1.0, 0.0, 0.0],
            [[x0, y0, z0], [x0, y0, z1], [x0, y1, z1], [x0, y1, z0]],
        ),
        (
            [1.0, 0.0, 0.0],
            [[x1, y0, z1], [x1, y0, z0], [x1, y1, z0], [x1, y1, z1]],
        ),
        (
            [0.0, 0.0, -1.0],
            [[x1, y0, z0], [x0, y0, z0], [x0, y1, z0], [x1, y1, z0]],
        ),
        (
            [0.0, 0.0, 1.0],
            [[x0, y0, z1], [x1, y0, z1], [x1, y1, z1], [x0, y1, z1]],
        ),
    ];

    // A rotated cube: bake the rotation about its (converted) pivot
    // into the corners and normals.
    let rot = conv_rot(cube.rotation);
    let matrix = (rot != [0.0; 3]).then(|| {
        glam::Mat3::from_euler(
            glam::EulerRot::ZYX,
            rot[2].to_radians(),
            rot[1].to_radians(),
            rot[0].to_radians(),
        )
    });
    let cube_pivot = conv_point(cube.pivot);
    let place = |p: [f32; 3]| -> [f32; 3] {
        let p = match matrix {
            Some(m) => {
                let v = glam::Vec3::from_array(p) - glam::Vec3::from_array(cube_pivot);
                (glam::Vec3::from_array(cube_pivot) + m * v).to_array()
            }
            None => p,
        };
        [
            p[0] - bone_pivot[0],
            p[1] - bone_pivot[1],
            p[2] - bone_pivot[2],
        ]
    };

    let (tw, th) = (model.texture_width, model.texture_height);
    let mut out = Vec::new();
    for (i, (normal, corners)) in faces.into_iter().enumerate() {
        let Some(rect) = rects[i] else { continue };
        let normal = match matrix {
            Some(m) => (m * glam::Vec3::from_array(normal)).to_array(),
            None => normal,
        };
        // The corner's UV: (u1, v0), (u0, v0), (u0, v1), (u1, v1).
        let uvs = [
            [rect[2], rect[1]],
            [rect[0], rect[1]],
            [rect[0], rect[3]],
            [rect[2], rect[3]],
        ];
        let vertices = std::array::from_fn(|j| {
            let p = place(corners[j]);
            [p[0], p[1], p[2], uvs[j][0] / tw, uvs[j][1] / th]
        });
        out.push(Polygon {
            normal,
            vertices,
            cull_back: false,
        });
    }
    out
}

/// The pack texture as RGBA at its own resolution: PNG-decoded
/// (the cosmetics decoder's settings), resampled by nearest texel
/// only when it exceeds the atlas region the glue patches it into
/// (`hud::YSM_MODEL_SIZE` square). Returns the pixels and the size.
pub(super) fn texture_rgba(png: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width, reader.info().height);
    if width == 0 || height == 0 {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size().unwrap_or(0)];
    let frame = reader.next_frame(&mut buf).ok()?;
    let pixels = &buf[..frame.buffer_size()];
    let rgba: Vec<u8> = match frame.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels
            .chunks(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .chunks(2)
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    let (w, h) = (width as usize, height as usize);
    if rgba.len() < w * h * 4 {
        return None;
    }
    let max = horizon_client::hud::YSM_MODEL_SIZE as usize;
    if w <= max && h <= max {
        return Some((rgba, width, height));
    }
    let f = (max as f32 / w as f32).min(max as f32 / h as f32);
    let nw = ((w as f32 * f).round() as usize).max(1);
    let nh = ((h as f32 * f).round() as usize).max(1);
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        for x in 0..nw {
            let s = ((y * h / nh) * w + x * w / nw) * 4;
            let d = (y * nw + x) * 4;
            out[d..d + 4].copy_from_slice(&rgba[s..s + 4]);
        }
    }
    Some((out, nw as u32, nh as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use horizon_ysm::model::{DynBone, DynCubeUv};

    fn one_cube_model() -> DynModel {
        DynModel {
            geometry_id: "geometry.test".into(),
            texture_width: 64.0,
            texture_height: 64.0,
            bones: vec![DynBone {
                name: "root".into(),
                parent: -1,
                pivot: [0.0, 0.0, 0.0],
                rotation: [0.0; 3],
                cubes: vec![DynCube {
                    origin: [0.0, 0.0, 0.0],
                    size: [16.0, 16.0, 16.0],
                    uv: DynCubeUv::Single([0.0, 0.0]),
                    pivot: [0.0; 3],
                    rotation: [0.0; 3],
                    inflate: 0.0,
                }],
            }],
            anims: Vec::new(),
        }
    }

    #[test]
    fn a_cube_lands_in_model_space() {
        let (tree, bind) = build(&one_cube_model());
        let root = &tree.children[0];
        // The bone's pivot (Bedrock feet origin) is the model origin.
        assert_eq!(bind["root"], [0.0, 24.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0]);
        assert_eq!(root.polygons.len(), 6);
        // The up face's first corner: model-space (0, 8, 16), made
        // local to the bone pivot (0, 24, 0), with the corner's UV
        // from the box layout ((32, 0) of a 64×64 texture).
        let up = &root.polygons[0];
        assert_eq!(up.normal, [0.0, -1.0, 0.0]);
        assert_eq!(up.vertices[0], [0.0, -16.0, 16.0, 0.5, 0.0]);
    }

    #[test]
    fn a_missing_face_is_not_drawn() {
        let mut model = one_cube_model();
        model.bones[0].cubes[0].uv = DynCubeUv::Faces([None; 6]);
        let (tree, _) = build(&model);
        assert!(tree.children[0].polygons.is_empty());
    }
}
