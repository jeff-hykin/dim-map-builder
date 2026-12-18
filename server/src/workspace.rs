//! One open session's logic, independent of HTTP: the map in the map frame, every edit (undoable), the cleanup
//! tools, floors and plans. The API and the MCP tools both call these; nothing here knows who asked.
use crate::session::{Annotations, BoxAnnotation, Floor, MapData, NamedLocation, PlaneAnnotation, PointAnnotation, Prism, SavedView, Session, Transform, UndoEntry};
use anyhow::{bail, Context, Result};
use mapping::edit::{Edit, Reach, Stroke};
use mapping::floor::{FloorModel, FloorOptions};
use mapping::floorplan::{rasterize, FloorPlan, PlanOptions};
use mapping::tf::Iso;
use mapping::voxels::{self, Box3};
use nalgebra::{Point3, UnitQuaternion, Vector3};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Where a tool acts: a box, the camera's view (its view-projection matrix, column-major, map frame), or everything.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Region {
    All,
    Box {
        #[serde(flatten)]
        region: crate::session::Box3Json,
    },
    View {
        matrix: [f32; 16],
    },
}

impl Region {
    pub fn contains(&self, p: [f32; 3]) -> bool {
        match self {
            Region::All => true,
            Region::Box { region } => Box3::from(*region).contains(p),
            Region::View { matrix: m } => {
                let x = m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12];
                let y = m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13];
                let z = m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14];
                let w = m[3] * p[0] + m[7] * p[1] + m[11] * p[2] + m[15];
                w > 0.0 && x.abs() <= w && y.abs() <= w && z.abs() <= w
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpResult {
    pub label: String,
    /// voxels this removed (or would remove, for a preview)
    pub changed: usize,
    pub remaining: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<Vec<[f32; 3]>>,
    /// a word on how it went (fill floor: the plane it filled on)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone)]
pub struct Workspace {
    pub session: Session,
    pub map: Option<MapData>,
    /// map-frame copies of `map.points` / `map.normals` (transform applied), rebuilt when the transform changes
    points: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    /// bumps whenever what the page draws as the map changes (deletions, transform, a new build)
    pub map_version: u64,
    /// set when the session is discarded: a late write (a view update, an edit in flight) must not recreate it
    pub discarded: bool,
    /// the local floor, for the map version and storey levels it was made from
    floor_cache: Option<(u64, Vec<f32>, Arc<FloorModel>)>,
    /// why dimSLAM should estimate the recording's odometry before a build (a lidar + IMU with no odometry:
    /// crate::pipeline::odometry_pending), or None; read from its streams when it's opened
    pub odometry_pending: Option<String>,
    /// the recording's own `global_map` cloud stream (mapping::recorded), which can be the map without Generate; read
    /// from its streams when it's opened
    pub recorded_map: Option<String>,
}

/// How high a Modify tool reaches: to `zEnd` (over the local floor when `relative`, else absolute z), or with
/// `fullColumn` up to just under the next storey.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ZEnd {
    pub z_end: Option<f32>,
    pub relative: bool,
    pub full_column: bool,
}

/// A Modify tool's stroke on a storey (map-frame x, y in meters).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "camelCase")]
pub enum Modify {
    #[serde(rename_all = "camelCase")]
    Erase {
        floor: usize,
        path: Vec<[f32; 2]>,
        radius: f32,
        #[serde(flatten)]
        reach: ZEnd,
    },
    #[serde(rename_all = "camelCase")]
    Draw { floor: usize, path: Vec<[f32; 2]>, width: f32, height: f32 },
    #[serde(rename_all = "camelCase")]
    Straighten {
        floor: usize,
        from: [f32; 2],
        to: [f32; 2],
        width: f32,
        /// the slab's thickness, m; none = the wall's own
        #[serde(default)]
        thickness: Option<f32>,
        #[serde(flatten)]
        reach: ZEnd,
    },
    /// fill the floor's holes under a brush stroke, on a plane fit to the floor around it
    #[serde(rename = "fill_floor", alias = "fillFloor")]
    FillFloor { floor: usize, path: Vec<[f32; 2]>, radius: f32 },
}

fn new_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    format!("{prefix}{:x}{:x}", now.as_millis() % 0xffffff, COUNTER.fetch_add(1, Ordering::Relaxed))
}

pub fn now_seconds() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

fn apply(value: &Iso, p: [f32; 3]) -> [f32; 3] {
    let v = value * Point3::new(p[0] as f64, p[1] as f64, p[2] as f64);
    [v.x as f32, v.y as f32, v.z as f32]
}

fn rotate(value: &Iso, n: [f32; 3]) -> [f32; 3] {
    let v = value.rotation * Vector3::new(n[0] as f64, n[1] as f64, n[2] as f64);
    [v.x as f32, v.y as f32, v.z as f32]
}

/// The heights a view draws at a click (map frame): its surfaces, and the floor where the view draws it apart from
/// them (a floor plan always shows its floor; unset: the same as the surfaces).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Shown {
    pub surfaces: [f32; 2],
    #[serde(default)]
    pub floor: Option<[f32; 2]>,
}

impl Shown {
    pub const ALL: Shown = Shown { surfaces: [f32::NEG_INFINITY, f32::INFINITY], floor: None };
}

impl Default for Shown {
    fn default() -> Self {
        Shown::ALL
    }
}

impl Workspace {
    pub fn new(session: Session, map: Option<MapData>) -> Workspace {
        let mut workspace = Workspace { session, map, points: Vec::new(), normals: Vec::new(), map_version: (now_seconds() * 1000.0) as u64, discarded: false, floor_cache: None, odometry_pending: None, recorded_map: None };
        workspace.refresh_frame();
        workspace.named_points_to_locations();
        workspace.areas_to_prisms();
        workspace
    }

    /// The map's camera colors changed: the page fetches its points again.
    pub fn colors_changed(&mut self) {
        self.map_version += 1;
    }

    /// A session's 2D areas (before zones had a height) become zones of the same kind, spanning the floor inside them
    /// plus 2 m: an area held its whole column.
    fn areas_to_prisms(&mut self) {
        if self.session.annotations.areas.is_empty() || self.map.is_none() {
            return;
        }
        let areas = std::mem::take(&mut self.session.annotations.areas);
        let model = self.floor_model().ok();
        let levels: Vec<f32> = self.session.annotations.floors.iter().map(|f| f.z).collect();
        for area in &areas {
            let level = levels.get(area.floor).copied().unwrap_or(0.0);
            let (low, high) = model.as_ref().and_then(|m| m.range_in_polygon(area.floor, &area.polygon)).unwrap_or((level, level));
            let prism = Prism { id: area.id.clone(), label: area.name.clone(), floor: area.floor, kind: area.kind.clone(), polygon: area.polygon.clone(), base: low, height: high - low + 2.0, source: "user".into() };
            self.session.annotations.prisms.push(prism);
        }
        self.session.history.push(format!("Areas on the floor plan are now zones ({})", areas.len()));
    }

    /// The base and height of a zone over `polygon` on storey `floor`: from the lowest floor inside it to `clearance`
    /// over the highest, so a ramp or a step under it is inside it whole.
    fn zone_span(&mut self, floor: usize, polygon: &[[f32; 2]], clearance: f32) -> Result<(f32, f32)> {
        let level = self.require_floor(floor)?[floor].z;
        let (low, high) = self.floor_model()?.range_in_polygon(floor, polygon).unwrap_or((level, level));
        Ok((low, high - low + clearance))
    }

    /// A session's named points on a floor plan (before they were dimos's named locations) become named locations,
    /// standing on the plan's storey there; a name already taken gets a number.
    fn named_points_to_locations(&mut self) {
        if self.session.annotations.plan_points.is_empty() || self.map.is_none() {
            return;
        }
        let points = std::mem::take(&mut self.session.annotations.plan_points);
        for point in &points {
            let mut name = point.name.clone();
            for n in 2.. {
                if !self.session.annotations.named_locations.iter().any(|l| l.name == name) {
                    break;
                }
                name = format!("{} {n}", point.name);
            }
            let frame = self.session.annotations.named_locations.first().map_or_else(|| mapping::names::frame(self.session.map()), |l| l.frame.clone());
            let z = self.resting_z(point.floor, point.position[0], point.position[1], None, Shown::ALL).unwrap_or(0.0);
            self.session.annotations.named_locations.push(NamedLocation { id: point.id.clone(), name, position: [point.position[0], point.position[1], z], frame, yaw: None });
        }
        self.session.history.push(format!("Named points on the floor plan are now named locations ({})", points.len()));
    }

    fn refresh_frame(&mut self) {
        self.map_version += 1;
        let transform = self.session.transform.iso();
        if let Some(map) = &self.map {
            self.points = map.points.iter().map(|p| apply(&transform, *p)).collect();
            self.normals = map.normals.iter().map(|n| rotate(&transform, *n)).collect();
        } else {
            self.points.clear();
            self.normals.clear();
        }
    }

    pub fn set_map(&mut self, map: MapData) {
        self.map = Some(map);
        self.session.stage = "map".into();
        self.refresh_frame();
    }

    /// Indices of voxels still in the map.
    pub fn visible(&self) -> Vec<u32> {
        let Some(map) = &self.map else { return Vec::new() };
        (0..self.points.len() as u32).filter(|i| !map.removed[*i as usize]).collect()
    }

    pub fn visible_points(&self) -> (Vec<u32>, Vec<[f32; 3]>, Vec<[f32; 3]>) {
        let indices = self.visible();
        let points = indices.iter().map(|i| self.points[*i as usize]).collect();
        let normals = indices.iter().map(|i| self.normals[*i as usize]).collect();
        (indices, points, normals)
    }

    pub fn remaining(&self) -> usize {
        self.map.as_ref().map_or(0, |m| m.removed.iter().filter(|r| !**r).count())
    }

    /// The map in the map frame, for the page: little-endian f32 xyz of every visible voxel.
    pub fn points_bytes(&self) -> Vec<u8> {
        let Some(map) = &self.map else { return Vec::new() };
        let mut out = Vec::with_capacity(self.points.len() * 12);
        for (index, p) in self.points.iter().enumerate() {
            if !map.removed[index] {
                for v in p {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        out
    }

    /// RGBA per voxel of points_bytes (the same voxels, in the same order); empty when the map has no camera colors.
    pub fn colors_bytes(&self) -> Vec<u8> {
        let Some(map) = self.map.as_ref().filter(|m| m.colors.len() == m.points.len()) else { return Vec::new() };
        map.colors.iter().zip(&map.removed).filter(|(_, removed)| !**removed).flat_map(|(c, _)| *c).collect()
    }

    pub fn paths(&self) -> serde_json::Value {
        let transform = self.session.transform.iso();
        let Some(map) = &self.map else { return serde_json::json!({}) };
        let moved = |path: &[[f32; 3]]| path.iter().map(|p| apply(&transform, *p)).collect::<Vec<_>>();
        serde_json::json!({
            "raw": moved(&map.raw_path),
            "corrected": moved(&map.corrected_path),
            "loops": map.loops.iter().map(|(a, b)| [apply(&transform, *a), apply(&transform, *b)]).collect::<Vec<_>>(),
        })
    }

    pub fn bounds(&self) -> Option<([f32; 3], [f32; 3])> {
        let (_, points, _) = self.visible_points();
        if points.is_empty() {
            return None;
        }
        let mut min = [f32::MAX; 3];
        let mut max = [f32::MIN; 3];
        for p in &points {
            for axis in 0..3 {
                min[axis] = min[axis].min(p[axis]);
                max[axis] = max[axis].max(p[axis]);
            }
        }
        Some((min, max))
    }

    fn record(&mut self, entry: UndoEntry) {
        self.session.history.push(entry.label.clone());
        if self.session.history.len() > 200 {
            self.session.history.remove(0);
        }
        self.session.undo.push(entry);
        if self.session.undo.len() > 500 {
            self.session.undo.remove(0);
        }
        self.session.redo.clear();
        self.session.revision += 1;
    }

    fn require_map(&self) -> Result<&MapData> {
        self.map.as_ref().context("no map yet: build the global map first")
    }

    /// Removes `indices` (of currently visible voxels) as one undoable step.
    pub fn delete(&mut self, label: &str, indices: Vec<u32>) -> Result<OpResult> {
        let map = self.map.as_mut().context("no map yet: build the global map first")?;
        let flipped: Vec<u32> = indices.into_iter().filter(|i| !map.removed[*i as usize]).collect();
        for i in &flipped {
            map.removed[*i as usize] = true;
        }
        let changed = flipped.len();
        if changed > 0 {
            self.map_version += 1;
            self.record(UndoEntry { label: format!("{label} ({changed} voxels)"), flipped, ..Default::default() });
        }
        Ok(OpResult { label: label.into(), changed, remaining: self.remaining(), preview: None, detail: None })
    }

    /// A cleanup / crop tool: compute its selection among visible voxels; delete it unless `preview`.
    pub fn op(&mut self, op: &str, params: &serde_json::Value, region: &Region, preview: bool) -> Result<OpResult> {
        self.require_map()?;
        let (indices, points, normals) = self.visible_points();
        let voxel = self.map.as_ref().unwrap().voxel_size;
        let number = |key: &str, default: f64| params.get(key).and_then(|v| v.as_f64()).unwrap_or(default);
        let in_region: Vec<bool> = points.iter().map(|p| region.contains(*p)).collect();
        let restrict = |selection: Vec<u32>| -> Vec<u32> { selection.into_iter().filter(|i| in_region[*i as usize]).collect() };
        let floors: Vec<f32> = if self.session.annotations.floors.is_empty() {
            voxels::floor_levels(&points, &normals, 1.8)
        } else {
            self.session.annotations.floors.iter().map(|f| f.z).collect()
        };
        let (label, local): (String, Vec<u32>) = match op {
            "floating" => {
                let min = number("minVoxels", 30.0) as usize;
                // groups judged on the whole map (a speck in view stays a speck), but only those in the region go
                let selection = voxels::select_floating(&points, voxel, min, None);
                let selection = selection.into_iter().filter(|i| in_region[*i as usize]).collect();
                (format!("Remove floating clusters < {min} voxels"), selection)
            }
            "outliers" => {
                let k = number("neighbors", 20.0) as usize;
                let ratio = number("stdRatio", 2.0) as f32;
                (format!("Remove statistical outliers (k={k}, σ×{ratio})"), restrict(voxels::select_outliers(&points, k, ratio, None)))
            }
            "floor" => {
                let thickness = number("thickness", (voxel * 1.6) as f64) as f32;
                (format!("Remove floor ({} level{})", floors.len(), if floors.len() == 1 { "" } else { "s" }), restrict(voxels::select_floor(&points, &normals, &floors, thickness, None)))
            }
            "walls" => {
                let min_height = number("minHeight", 0.3) as f32;
                (String::from("Remove walls"), restrict(voxels::select_walls(&points, &normals, &floors, min_height, None)))
            }
            "keepWalls" => {
                let min_height = number("minHeight", 0.3) as f32;
                let walls: std::collections::HashSet<u32> = voxels::select_walls(&points, &normals, &floors, min_height, None).into_iter().collect();
                (String::from("Keep only walls"), (0..points.len() as u32).filter(|i| !walls.contains(i) && in_region[*i as usize]).collect())
            }
            "cropOutside" => {
                let Region::Box { region } = region else { bail!("cropOutside needs a box region") };
                (String::from("Crop to box"), voxels::select_box(&points, &Box3::from(*region), false))
            }
            "deleteInside" | "delete" => (String::from("Delete selection"), (0..points.len() as u32).filter(|i| in_region[*i as usize]).collect()),
            "cropHeight" => {
                let (low, high) = (number("zMin", f64::NEG_INFINITY) as f32, number("zMax", f64::INFINITY) as f32);
                (format!("Crop heights to {low:.2}..{high:.2} m"), voxels::select_outside_heights(&points, low, high))
            }
            other => bail!("unknown op {other} (floating, outliers, floor, walls, keepWalls, cropOutside, deleteInside, cropHeight)"),
        };
        let global: Vec<u32> = local.iter().map(|i| indices[*i as usize]).collect();
        if preview {
            let sample: Vec<[f32; 3]> = local.iter().take(200_000).map(|i| points[*i as usize]).collect();
            return Ok(OpResult { label, changed: global.len(), remaining: self.remaining(), preview: Some(sample), detail: None });
        }
        self.delete(&label, global)
    }

    /// Replace the map-frame transform; annotations move with the map so they stay on what they marked.
    pub fn set_transform(&mut self, label: &str, transform: Transform) -> Result<()> {
        let before = self.session.transform;
        let delta = transform.iso() * before.iso().inverse();
        let annotations_before = self.session.annotations.clone();
        let mut annotations = annotations_before.clone();
        move_annotations(&mut annotations, &delta);
        let plans_before = self.session.plans.clone();
        self.session.transform = transform;
        self.session.annotations = annotations.clone();
        // plans are rasters of the old frame: they go stale
        self.session.plans.clear();
        self.refresh_frame();
        self.record(UndoEntry {
            label: label.into(),
            transform: Some((before, transform)),
            annotations: Some((annotations_before, annotations)),
            plans: Some((plans_before, Vec::new())),
            ..Default::default()
        });
        Ok(())
    }

    /// Spin the map about the vertical axis through the map's center.
    pub fn rotate_yaw(&mut self, degrees: f64) -> Result<()> {
        let center = self.bounds().map(|(a, b)| Vector3::new(((a[0] + b[0]) / 2.0) as f64, ((a[1] + b[1]) / 2.0) as f64, 0.0)).unwrap_or_default();
        let spin = Iso::rotation_wrt_point(UnitQuaternion::from_axis_angle(&Vector3::z_axis(), degrees.to_radians()), Point3::from(center));
        let transform = Transform::from_iso(&(spin * self.session.transform.iso()));
        self.set_transform(&format!("Rotate {degrees:.1}°"), transform)
    }

    /// Tilt the map so its main floor is level (its up-facing voxels' mean normal becomes +z) and sits at z = 0.
    pub fn level(&mut self) -> Result<Vector3<f64>> {
        self.require_map()?;
        let (_, points, normals) = self.visible_points();
        let floors = voxels::floor_levels(&points, &normals, 1.8);
        let lowest = floors.first().copied().context("no floor found to level against")?;
        let mut up = Vector3::zeros();
        for (p, n) in points.iter().zip(&normals) {
            if n[2] > 0.85 && (p[2] - lowest).abs() < 0.15 {
                up += Vector3::new(n[0] as f64, n[1] as f64, n[2] as f64);
            }
        }
        let up = up.try_normalize(1e-9).context("no floor normals")?;
        let tilt = UnitQuaternion::rotation_between(&up, &Vector3::z()).unwrap_or_default();
        let lift = Iso::from_parts(nalgebra::Translation3::new(0.0, 0.0, -lowest as f64), UnitQuaternion::identity());
        let transform = Transform::from_iso(&(lift * Iso::from_parts(nalgebra::Translation3::identity(), tilt) * self.session.transform.iso()));
        self.set_transform(&format!("Level the floor ({:.2}° tilt)", tilt.angle().to_degrees()), transform)?;
        Ok(up)
    }

    /// The storeys' floor heights: the floor plans' floors once generated, else detected.
    pub fn levels(&self) -> Vec<f32> {
        if !self.session.annotations.floors.is_empty() {
            return self.session.annotations.floors.iter().map(|f| f.z).collect();
        }
        let (_, points, normals) = self.visible_points();
        voxels::floor_levels(&points, &normals, 1.8)
    }

    /// The local floor of the map as it is now (cached until the map or the storeys change).
    pub fn floor_model(&mut self) -> Result<Arc<FloorModel>> {
        let voxel = self.require_map()?.voxel_size;
        let levels = self.levels();
        if let Some((version, cached_levels, model)) = &self.floor_cache {
            if *version == self.map_version && *cached_levels == levels {
                return Ok(model.clone());
            }
        }
        let (_, points, normals) = self.visible_points();
        let model = Arc::new(mapping::floor::build(&points, &normals, voxel, &levels, &FloorOptions::default()));
        self.floor_cache = Some((self.map_version, levels, model.clone()));
        Ok(model)
    }

    /// Erase / draw / straighten a wall / fill the floor on a storey, as one undoable edit.
    pub fn modify(&mut self, request: &Modify) -> Result<OpResult> {
        let model = self.floor_model()?;
        let voxel = self.require_map()?.voxel_size;
        let (_, points, normals) = self.visible_points();
        let storey = match request {
            Modify::Erase { floor, .. } | Modify::Draw { floor, .. } | Modify::Straighten { floor, .. } | Modify::FillFloor { floor, .. } => *floor,
        };
        let band = model.storeys.get(storey).with_context(|| format!("no floor {storey} (floors: 0..{})", model.storeys.len()))?.band;
        let floor_at = |x: f32, y: f32| model.height_at(storey, x, y);
        // erase: where the floor model has no estimate (off its edge), the storey's level stands in for the floor
        let level = model.storeys[storey].level;
        let erase_floor_at = |x: f32, y: f32| Some(model.height_at(storey, x, y).unwrap_or(level));
        // the storey's top: the next storey's band, or 3 m over the top storey's floor (not its roof)
        let storey_top = if storey + 1 < model.storeys.len() { band[1] } else { band[0] + 3.25 };
        let reach = |z: &ZEnd| -> Result<Reach> {
            if z.full_column {
                return Ok(Reach { above_floor: None, top: storey_top, bottom: band[0] });
            }
            let end = z.z_end.context("zEnd (or fullColumn) is required")?;
            Ok(if z.relative { Reach { above_floor: Some(end), top: f32::MAX, bottom: band[0] } } else { Reach { above_floor: None, top: end, bottom: band[0] } })
        };
        let mut detail = None;
        let (label, edit) = match request {
            Modify::Erase { path, radius, reach: z, .. } => {
                if path.is_empty() {
                    bail!("erase needs a path");
                }
                let edit = mapping::edit::erase(&points, &normals, voxel, &Stroke { path: path.clone(), radius: *radius }, erase_floor_at, reach(z)?);
                (format!("Erase (r {:.2} m)", radius), edit)
            }
            Modify::Draw { path, width, height, .. } => {
                if path.is_empty() {
                    bail!("draw needs a path");
                }
                let edit = mapping::edit::draw(&points, &normals, voxel, &Stroke { path: path.clone(), radius: (width / 2.0).max(voxel / 2.0) }, floor_at, *height);
                (format!("Draw ({:.2} m wide, {:.2} m tall)", width, height), edit)
            }
            Modify::Straighten { from, to, width, thickness, reach: z, .. } => {
                // a wall is rebuilt and cleaned full height, floor to the storey's top, whatever the slice shows
                let _ = z;
                let full = reach(&ZEnd { full_column: true, ..Default::default() })?;
                let edit = mapping::edit::straighten(&points, &normals, voxel, *from, *to, *width, *thickness, floor_at, full);
                if edit.add.is_empty() {
                    bail!("no wall found along that line (drag along a wall, or widen the band)");
                }
                (format!("Straighten wall ({:.1} m)", (to[0] - from[0]).hypot(to[1] - from[1])), edit)
            }
            Modify::FillFloor { path, radius, .. } => {
                // the plane's samples are the floor near the model's estimate; off its edge, near the storey's level
                let fill = mapping::edit::fill_floor(&points, &normals, voxel, &Stroke { path: path.clone(), radius: *radius }, erase_floor_at, band)?;
                detail = Some(format!("on a plane at z {:.2} m, {:.1}° tilt, {:.0} cm thick", fill.height, fill.tilt_degrees, fill.thickness * 100.0));
                (format!("Fill floor ({:.2} m²)", fill.area), fill.edit)
            }
        };
        let erasing = matches!(request, Modify::Erase { .. });
        let entries = self.session.undo.len();
        let mut result = self.apply_edit(&label, edit)?;
        result.detail = detail;
        if erasing && self.session.undo.len() > entries {
            // what an erase removed stays removed when the map is built again (`carry_erased`)
            let points = &self.require_map()?.points;
            let flipped = &self.session.undo[entries].flipped;
            let erased: Vec<[f32; 3]> = flipped.iter().map(|i| points[*i as usize]).collect();
            self.session.erased.extend(erased.iter().copied());
            self.session.undo[entries].erased = erased;
        }
        Ok(result)
    }

    /// After a rebuild: hides the new map's voxels where an erase removed one before (by voxel, in the recording's
    /// frame), so erasing outlives "Generate". Returns how many it hid.
    pub fn carry_erased(&mut self) -> usize {
        let Some(map) = self.map.as_mut() else { return 0 };
        if self.session.erased.is_empty() {
            return 0;
        }
        let voxel = map.voxel_size;
        let erased: std::collections::HashSet<voxels::Key> = self.session.erased.iter().map(|p| voxels::key_of(*p, voxel)).collect();
        let mut hidden = 0;
        for (index, p) in map.points.iter().enumerate() {
            if !map.removed[index] && erased.contains(&voxels::key_of(*p, voxel)) {
                map.removed[index] = true;
                hidden += 1;
            }
        }
        if hidden > 0 {
            self.map_version += 1;
        }
        hidden
    }

    /// Applies an edit computed on `visible_points()` (indices into that list) as one undoable step.
    fn apply_edit(&mut self, label: &str, edit: Edit) -> Result<OpResult> {
        let indices = self.visible();
        let inverse = self.session.transform.iso().inverse();
        let map = self.map.as_mut().context("no map yet: build the global map first")?;
        let flipped: Vec<u32> = edit.remove.iter().map(|i| indices[*i as usize]).collect();
        for i in &flipped {
            map.removed[*i as usize] = true;
        }
        let first = map.points.len() as u32;
        // stored in the recording's world frame, like the built voxels
        for (p, n) in edit.add.iter().zip(&edit.add_normals) {
            map.points.push(apply(&inverse, *p));
            map.normals.push(rotate(&inverse, *n));
            map.removed.push(false);
            if !map.colors.is_empty() {
                map.colors.push([0; 4]);
            }
        }
        self.points.extend(&edit.add);
        self.normals.extend(&edit.add_normals);
        let added: Vec<u32> = (first..first + edit.add.len() as u32).collect();
        let changed = flipped.len() + added.len();
        if changed > 0 {
            self.map_version += 1;
            self.record(UndoEntry { label: format!("{label}: -{} +{} voxels", flipped.len(), added.len()), flipped, added, ..Default::default() });
        }
        Ok(OpResult { label: label.into(), changed, remaining: self.remaining(), preview: None, detail: None })
    }

    pub fn undo(&mut self) -> Option<String> {
        let entry = self.session.undo.pop()?;
        self.unapply(&entry, true);
        let label = entry.label.clone();
        self.session.redo.push(entry);
        self.session.revision += 1;
        self.session.history.push(format!("Undo: {label}"));
        Some(label)
    }

    pub fn redo(&mut self) -> Option<String> {
        let entry = self.session.redo.pop()?;
        self.unapply(&entry, false);
        let label = entry.label.clone();
        self.session.undo.push(entry);
        self.session.revision += 1;
        self.session.history.push(format!("Redo: {label}"));
        Some(label)
    }

    fn unapply(&mut self, entry: &UndoEntry, undo: bool) {
        // an erase's voxels leave (undo) or rejoin (redo) the list carried over a rebuild; undo is last-in-first-out
        if undo {
            let keep = self.session.erased.len().saturating_sub(entry.erased.len());
            self.session.erased.truncate(keep);
        } else {
            self.session.erased.extend(entry.erased.iter().copied());
        }
        if let Some(map) = self.map.as_mut() {
            for i in &entry.flipped {
                map.removed[*i as usize] = !undo;
            }
            for i in &entry.added {
                map.removed[*i as usize] = undo;
            }
        }
        if !entry.flipped.is_empty() || !entry.added.is_empty() {
            self.map_version += 1;
        }
        if let Some((before, after)) = &entry.annotations {
            self.session.annotations = if undo { before.clone() } else { after.clone() };
        }
        if let Some((before, after)) = &entry.plans {
            self.session.plans = if undo { before.clone() } else { after.clone() };
        }
        if let Some((before, after)) = &entry.transform {
            self.session.transform = if undo { *before } else { *after };
            self.refresh_frame();
        }
    }

    /// Any annotation change, as one undoable step.
    pub fn edit_annotations(&mut self, label: &str, change: impl FnOnce(&mut Annotations) -> Result<()>) -> Result<()> {
        let before = self.session.annotations.clone();
        let mut after = before.clone();
        change(&mut after)?;
        if after == before {
            return Ok(());
        }
        self.session.annotations = after.clone();
        self.record(UndoEntry { label: label.into(), annotations: Some((before, after)), ..Default::default() });
        Ok(())
    }

    pub fn add_box(&mut self, label: &str, region: Box3, source: &str) -> Result<String> {
        let id = new_id("box-");
        let annotation = BoxAnnotation { id: id.clone(), label: label.into(), region: region.into(), color: None, source: source.into() };
        self.edit_annotations(&format!("Add box \"{label}\""), |a| {
            a.boxes.push(annotation);
            Ok(())
        })?;
        Ok(id)
    }

    pub fn add_plane(&mut self, label: &str, center: [f32; 3], normal: [f32; 3], size: [f32; 2], source: &str) -> Result<String> {
        let id = new_id("plane-");
        let n = Vector3::new(normal[0], normal[1], normal[2]).try_normalize(1e-6).unwrap_or(Vector3::z());
        let annotation = PlaneAnnotation { id: id.clone(), label: label.into(), center, normal: [n.x, n.y, n.z], size, source: source.into() };
        self.edit_annotations(&format!("Add plane \"{label}\""), |a| {
            a.planes.push(annotation);
            Ok(())
        })?;
        Ok(id)
    }

    pub fn add_point(&mut self, label: &str, position: [f32; 3], source: &str) -> Result<String> {
        let id = new_id("point-");
        let annotation = PointAnnotation { id: id.clone(), label: label.into(), position, source: source.into() };
        self.edit_annotations(&format!("Add point \"{label}\""), |a| {
            a.points.push(annotation);
            Ok(())
        })?;
        Ok(id)
    }

    /// Patch any annotation by id with the fields given (JSON merge), or delete it.
    pub fn update_annotation(&mut self, id: &str, patch: Option<&serde_json::Value>) -> Result<()> {
        let label = match patch {
            Some(_) => format!("Edit {id}"),
            None => format!("Delete {id}"),
        };
        // a zone's corners moved without a new base or height: it is refitted to the floor inside it, keeping its
        // clearance over the highest floor
        let mut patch = patch.cloned();
        if let (Some(object), Some(prism)) = (patch.as_mut().and_then(|p| p.as_object_mut()), self.session.annotations.prisms.iter().find(|p| p.id == id).cloned()) {
            if let (Some(polygon), false, false) = (object.get("polygon").cloned(), object.contains_key("base"), object.contains_key("height")) {
                let polygon: Vec<[f32; 2]> = serde_json::from_value(polygon).context("polygon: [[x, y], ...]")?;
                let (_, old_high) = self.zone_span(prism.floor, &prism.polygon, 0.0).map(|(low, rise)| (low, low + rise))?;
                let clearance = (prism.base + prism.height - old_high).max(0.01);
                let (base, height) = self.zone_span(prism.floor, &polygon, clearance)?;
                object.insert("base".into(), serde_json::json!(base));
                object.insert("height".into(), serde_json::json!(height));
            }
        }
        let patch = patch.as_ref();
        self.edit_annotations(&label, |a| {
            fn patch_list<T: Serialize + for<'de> Deserialize<'de>>(list: &mut Vec<T>, id: &str, patch: Option<&serde_json::Value>, get_id: impl Fn(&T) -> &str) -> Result<bool> {
                let Some(index) = list.iter().position(|item| get_id(item) == id) else { return Ok(false) };
                match patch {
                    None => {
                        list.remove(index);
                    }
                    Some(patch) => {
                        let mut value = serde_json::to_value(&list[index])?;
                        merge(&mut value, patch);
                        value["id"] = serde_json::Value::String(id.to_string());
                        list[index] = serde_json::from_value(value).context("invalid annotation fields")?;
                    }
                }
                Ok(true)
            }
            let found = patch_list(&mut a.boxes, id, patch, |x| &x.id)?
                || patch_list(&mut a.planes, id, patch, |x| &x.id)?
                || patch_list(&mut a.points, id, patch, |x| &x.id)?
                || patch_list(&mut a.plan_points, id, patch, |x| &x.id)?
                || patch_list(&mut a.named_locations, id, patch, |x| &x.id)?
                || patch_list(&mut a.prisms, id, patch, |x| &x.id)?
                || patch_list(&mut a.views, id, patch, |x| &x.id)?;
            if !found {
                bail!("no annotation {id}");
            }
            // dimos keeps named locations by name: two of one name would be one on the robot
            let mut names: Vec<&str> = a.named_locations.iter().map(|l| l.name.as_str()).collect();
            names.sort();
            if let Some(twice) = names.windows(2).find(|w| w[0] == w[1]) {
                bail!("there's already a location named \"{}\"", twice[0]);
            }
            Ok(())
        })
    }

    /// A named location (dimos's premap kind) at `position`, standing only on what `shown` says the view draws (map frame), in the frame the list already has (else the
    /// map's own, `map/<name>`). With a map it stands where it was put down ([Workspace::resting_z]): at [x, y] on
    /// storey `floor` (a click on the floor plan), or on what is at or under [x, y, z] (a click on the 3D map).
    pub fn add_named_location(&mut self, name: &str, position: &[f32], floor: Option<usize>, shown: Shown, yaw: Option<f32>) -> Result<String> {
        let name = name.trim();
        if name.is_empty() {
            bail!("a named location needs a name");
        }
        if self.session.annotations.named_locations.iter().any(|l| l.name == name) {
            bail!("there's already a location named \"{name}\"");
        }
        let position = match (position, floor) {
            ([x, y], Some(floor)) => [*x, *y, self.resting_z(floor, *x, *y, None, shown)?],
            ([x, y, z], None) if self.map.is_some() => {
                let floor = self.storey_at(*z);
                [*x, *y, self.resting_z(floor, *x, *y, Some(*z), shown)?]
            }
            ([x, y, z], _) => [*x, *y, *z],
            _ => bail!("a named location's position is [x, y] with a floor, or [x, y, z]"),
        };
        let frame = self.session.annotations.named_locations.first().map_or_else(|| mapping::names::frame(self.session.map()), |l| l.frame.clone());
        let id = new_id("place-");
        let location = NamedLocation { id: id.clone(), name: name.into(), position, frame, yaw };
        self.edit_annotations(&format!("Add named location \"{name}\""), |a| {
            a.named_locations.push(location);
            Ok(())
        })?;
        Ok(id)
    }

    /// The storey whose floor is just under height z (the page's storeyAt).
    pub fn storey_at(&self, z: f32) -> usize {
        self.levels().iter().rposition(|level| *level <= z + 0.5).unwrap_or(0)
    }

    /// The height a named location stands at on (x, y) of storey `floor`: the top of the highest surface there (the
    /// floor, or what stands on it: a table, a shelf, a box) that is at most `below` (a 3D click's height, else 1.5 m
    /// over the storey's level, under the next storey) and in sight (`shown`: the heights the view draws there), never
    /// a speck in the air (a surface is a few up-facing voxels across). With none, the storey's local floor where
    /// `floor_shown` draws it, else the 3D click itself (what was clicked is in sight), else that floor anyway.
    pub fn resting_z(&mut self, floor: usize, x: f32, y: f32, below: Option<f32>, shown: Shown) -> Result<f32> {
        let voxel = self.require_map()?.voxel_size;
        let levels = self.levels();
        let level = *levels.get(floor).with_context(|| format!("no floor {floor} ({} floors)", levels.len()))?;
        let band = mapping::floor::bands(&levels)[floor];
        let (low, top) = (band[0].max(shown.surfaces[0]), below.map_or(level + 1.5, |z| z + voxel / 2.0).min(band[1]).min(shown.surfaces[1]));
        let radius = voxel * 1.5;
        let removed = &self.require_map()?.removed;
        // per voxel layer: up-facing voxels within `radius` of (x, y), and their highest center
        let mut layers: std::collections::BTreeMap<i32, (usize, f32)> = Default::default();
        for (index, (p, n)) in self.points.iter().zip(&self.normals).enumerate() {
            if removed[index] || n[2] < 0.8 || p[2] < low || p[2] > top || (p[0] - x).powi(2) + (p[1] - y).powi(2) > radius * radius {
                continue;
            }
            let layer = layers.entry((p[2] / voxel).floor() as i32).or_insert((0, f32::MIN));
            layer.0 += 1;
            layer.1 = layer.1.max(p[2]);
        }
        if let Some((_, (_, z))) = layers.iter().rev().find(|(_, (count, _))| *count >= 3) {
            return Ok(z + voxel / 2.0);
        }
        let ground = self.floor_model()?.height_at(floor, x, y).unwrap_or(level);
        let floor_shown = shown.floor.unwrap_or(shown.surfaces);
        Ok(match below {
            _ if ground >= floor_shown[0] - voxel && ground <= floor_shown[1] + voxel => ground + voxel / 2.0,
            Some(z) => z,
            None => ground + voxel / 2.0,
        })
    }

    /// The storeys (named once, then kept: plan annotations refer to them by index), checked to have `floor`.
    fn require_floor(&self, floor: usize) -> Result<Vec<Floor>> {
        let floors = if self.session.annotations.floors.is_empty() {
            let levels = self.levels();
            levels.iter().enumerate().map(|(index, z)| Floor { index, name: if levels.len() == 1 { "Floor".into() } else { format!("Floor {}", index + 1) }, z: *z }).collect()
        } else {
            self.session.annotations.floors.clone()
        };
        if floors.iter().any(|f| f.index == floor) {
            Ok(floors)
        } else {
            bail!("no floor {floor} (floors: {:?})", floors.iter().map(|f| f.index).collect::<Vec<_>>())
        }
    }

    /// A zone on a storey: a polygon standing from the lowest floor inside it to `height` over the highest (a ramp
    /// under it is inside it whole), or from `base` up by `height` when a base is given.
    pub fn add_prism(&mut self, floor: usize, label: &str, kind: &str, polygon: Vec<[f32; 2]>, height: f32, base: Option<f32>, source: &str) -> Result<String> {
        let floors = self.require_floor(floor)?;
        if polygon.len() < 3 {
            bail!("a polygon needs at least 3 corners");
        }
        let (base, height) = match base {
            Some(base) => (base, height),
            None => self.zone_span(floor, &polygon, height)?,
        };
        let id = new_id("poly-");
        let kind = if kind.is_empty() { "no-go" } else { kind };
        let prism = Prism { id: id.clone(), label: label.into(), floor, kind: kind.into(), polygon, base, height: height.max(0.01), source: source.into() };
        self.edit_annotations(&format!("Add {kind} zone \"{label}\""), |a| {
            a.floors = floors;
            a.prisms.push(prism);
            Ok(())
        })?;
        Ok(id)
    }

    /// Set or clear the slicer's view (an annotation: undoable, saved with the map; it removes nothing).
    /// What the map is saved under inside the recording (crate::session::Session::set_map_name): refused when it
    /// isn't a plain identifier, since it becomes the map's tf frame and part of every stream name. Returns the name
    /// as taken.
    pub fn set_map_name(&mut self, name: &str) -> Result<String> {
        let before = self.session.map().to_string();
        self.session.set_map_name(name)?;
        if self.session.map_name != before {
            self.session.revision += 1;
            self.session.history.push(format!("The map is saved as \"{}\" (was \"{before}\")", self.session.map_name));
        }
        Ok(self.session.map_name.clone())
    }

    pub fn set_slice(&mut self, slice: Option<crate::session::Slice>) -> Result<()> {
        let label = if slice.is_some() { "Slice the map" } else { "Reset the slice" };
        self.edit_annotations(label, |a| {
            a.slice = slice;
            Ok(())
        })
    }

    /// The yaw that lines the map's walls up with x and y (minus their dominant direction), radians.
    pub fn alignment_yaw(&self) -> Option<f32> {
        let (_, _, normals) = self.visible_points();
        voxels::dominant_wall_angle(&normals).map(|angle| -angle)
    }

    /// A saved 2D view (a "2D map") of a storey.
    pub fn add_view(&mut self, mut view: SavedView) -> Result<String> {
        let floors = self.require_floor(view.floor)?;
        view.id = new_id("view-");
        let id = view.id.clone();
        self.edit_annotations(&format!("Save view \"{}\"", view.name), |a| {
            a.floors = floors;
            a.views.push(view);
            Ok(())
        })?;
        Ok(id)
    }

    /// Detect floors (or use `levels`), rasterize a plan per floor, as one undoable step.
    pub fn generate_plans(&mut self, multi_floor: bool, levels: Option<Vec<f32>>, options: PlanOptions) -> Result<Vec<Floor>> {
        self.require_map()?;
        let (_, points, normals) = self.visible_points();
        let mut found = match levels {
            Some(levels) if !levels.is_empty() => levels,
            _ => voxels::floor_levels(&points, &normals, 1.8),
        };
        found.sort_by(|a, b| a.total_cmp(b));
        if found.is_empty() {
            bail!("no floor found (no large horizontal surface)");
        }
        if !multi_floor {
            found.truncate(1);
        }
        let floors: Vec<Floor> = found
            .iter()
            .enumerate()
            .map(|(index, z)| Floor { index, name: if found.len() == 1 { "Floor".into() } else { format!("Floor {}", index + 1) }, z: *z })
            .collect();
        let plans: Vec<FloorPlan> = found.iter().enumerate().map(|(index, z)| rasterize(&points, *z, found.get(index + 1).copied(), &options)).collect();
        let annotations_before = self.session.annotations.clone();
        let mut annotations = annotations_before.clone();
        // keep plan annotations of floors that still exist (matched by index)
        let names: Vec<String> = annotations.floors.iter().map(|f| f.name.clone()).collect();
        annotations.floors = floors
            .iter()
            .map(|f| Floor { name: names.get(f.index).cloned().filter(|n| !n.is_empty() && found.len() > 1 || found.len() == 1).unwrap_or(f.name.clone()), ..f.clone() })
            .collect();
        annotations.plan_points.retain(|p| p.floor < floors.len());
        annotations.prisms.retain(|p| p.floor < floors.len());
        let plans_before = std::mem::replace(&mut self.session.plans, plans.clone());
        self.session.annotations = annotations.clone();
        self.record(UndoEntry {
            label: format!("Generate {} floor plan{}", floors.len(), if floors.len() == 1 { "" } else { "s" }),
            annotations: Some((annotations_before, annotations.clone())),
            plans: Some((plans_before, plans)),
            ..Default::default()
        });
        Ok(annotations.floors)
    }

    /// The tightest box around the non-floor voxels in `region` (the agent's "fit a box to that").
    pub fn fit_box(&self, region: &Box3) -> Result<(Box3, usize)> {
        self.require_map()?;
        let (_, points, normals) = self.visible_points();
        let floors: Vec<f32> = self.session.annotations.floors.iter().map(|f| f.z).collect();
        let floors = if floors.is_empty() { voxels::floor_levels(&points, &normals, 1.8) } else { floors };
        voxels::fit_box(&points, Some(&normals), region, &floors).context("fewer than 4 voxels (above the floor) in that region")
    }

    /// Voxels near a point / within a box, summarized (count, bounds, height range): the agent's way to probe.
    pub fn query(&self, region: &Region, limit: usize) -> serde_json::Value {
        let (_, points, normals) = self.visible_points();
        let mut found: Vec<([f32; 3], [f32; 3])> = points.iter().zip(&normals).filter(|(p, _)| region.contains(**p)).map(|(p, n)| (*p, *n)).collect();
        let count = found.len();
        let mut min = [f32::MAX; 3];
        let mut max = [f32::MIN; 3];
        let (mut horizontal, mut vertical) = (0, 0);
        for (p, n) in &found {
            for axis in 0..3 {
                min[axis] = min[axis].min(p[axis]);
                max[axis] = max[axis].max(p[axis]);
            }
            if n[2].abs() > 0.8 {
                horizontal += 1;
            } else if n[2].abs() < 0.3 && (n[0] != 0.0 || n[1] != 0.0) {
                vertical += 1;
            }
        }
        let step = (found.len() / limit.max(1)).max(1);
        found = found.into_iter().step_by(step).take(limit).collect();
        serde_json::json!({
            "count": count,
            "min": if count > 0 { Some(min) } else { None },
            "max": if count > 0 { Some(max) } else { None },
            "horizontalSurfaceVoxels": horizontal,
            "verticalSurfaceVoxels": vertical,
            "sample": found.iter().map(|(p, _)| p.map(|v| (v * 100.0).round() / 100.0)).collect::<Vec<_>>(),
        })
    }
}

fn merge(target: &mut serde_json::Value, patch: &serde_json::Value) {
    match (target, patch) {
        (serde_json::Value::Object(target), serde_json::Value::Object(patch)) => {
            for (key, value) in patch {
                match target.get_mut(key) {
                    Some(existing) if existing.is_object() && value.is_object() => merge(existing, value),
                    _ => {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (target, patch) => *target = patch.clone(),
    }
}

fn move_annotations(annotations: &mut Annotations, delta: &Iso) {
    let yaw_delta = delta.rotation.euler_angles().2 as f32;
    for b in &mut annotations.boxes {
        b.region.center = apply(delta, b.region.center);
        b.region.yaw += yaw_delta;
    }
    for p in &mut annotations.planes {
        p.center = apply(delta, p.center);
        p.normal = rotate(delta, p.normal);
    }
    for p in &mut annotations.points {
        p.position = apply(delta, p.position);
    }
    for l in &mut annotations.named_locations {
        if let Some(yaw) = l.yaw {
            let step = rotate(delta, [yaw.cos(), yaw.sin(), 0.0]);
            l.yaw = Some(step[1].atan2(step[0]));
        }
        l.position = apply(delta, l.position);
    }
    for f in &mut annotations.floors {
        f.z = apply(delta, [0.0, 0.0, f.z])[2];
    }
    for p in &mut annotations.plan_points {
        let moved = apply(delta, [p.position[0], p.position[1], 0.0]);
        p.position = [moved[0], moved[1]];
    }
    for a in &mut annotations.areas {
        for corner in &mut a.polygon {
            let moved = apply(delta, [corner[0], corner[1], 0.0]);
            *corner = [moved[0], moved[1]];
        }
    }
    for p in &mut annotations.prisms {
        let n = p.polygon.len().max(1) as f32;
        let center = [p.polygon.iter().map(|c| c[0]).sum::<f32>() / n, p.polygon.iter().map(|c| c[1]).sum::<f32>() / n];
        p.base = apply(delta, [center[0], center[1], p.base])[2];
        for corner in &mut p.polygon {
            let moved = apply(delta, [corner[0], corner[1], 0.0]);
            *corner = [moved[0], moved[1]];
        }
    }
    for v in &mut annotations.views {
        if let Some(center) = &mut v.center {
            let moved = apply(delta, [center[0], center[1], 0.0]);
            *center = [moved[0], moved[1]];
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// a 6 x 6 m room: floor, two walls, a table, and some floating specks
    pub fn room_map() -> MapData {
        // voxel centers sit mid-cell, like the ray tracer's: (k + 0.5) * 0.05
        let at = |k: i32| (k as f32 + 0.5) * 0.05;
        let mut points = Vec::new();
        for i in 0..120 {
            for j in 0..120 {
                points.push([at(i), at(j), at(0)]);
            }
            for k in 1..51 {
                points.push([at(i), at(0), at(k)]);
                points.push([at(0), at(i), at(k)]);
            }
        }
        for i in 0..24 {
            for j in 0..16 {
                points.push([at(40 + i), at(60 + j), at(15)]);
            }
        }
        points.extend([[at(60), at(20), at(32)], [at(61), at(20), at(32)], [at(100), at(100), at(42)]]);
        let normals = voxels::normals(&points, 0.18);
        let n = points.len();
        MapData { voxel_size: 0.05, points, normals, removed: vec![false; n], ..Default::default() }
    }

    #[test]
    fn edits_undo_and_redo() {
        let mut ws = Workspace::new(Session { stage: "map".into(), ..Default::default() }, Some(room_map()));
        let total = ws.remaining();
        let floating = ws.op("floating", &serde_json::json!({ "minVoxels": 10 }), &Region::All, false).unwrap();
        assert_eq!(floating.changed, 3);
        let floor = ws.op("floor", &serde_json::json!({}), &Region::All, false).unwrap();
        assert!(floor.changed > 10_000, "{}", floor.changed);
        assert_eq!(ws.remaining(), total - 3 - floor.changed);
        ws.undo();
        ws.undo();
        assert_eq!(ws.remaining(), total);
        ws.redo();
        assert_eq!(ws.remaining(), total - 3);
        // a preview changes nothing
        let preview = ws.op("walls", &serde_json::json!({}), &Region::All, true).unwrap();
        assert!(preview.changed > 5000 && preview.preview.is_some());
        assert_eq!(ws.remaining(), total - 3);
        // view-frustum region: an orthographic box x,y in [-1,1] → only points with |x|,|y|,|z| <= 1
        let identity = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];
        assert!(Region::View { matrix: identity }.contains([0.5, 0.5, 0.5]));
        assert!(!Region::View { matrix: identity }.contains([1.5, 0.5, 0.5]));
    }

    #[test]
    fn modify_tools_undo_and_redo() {
        let mut ws = Workspace::new(Session { stage: "map".into(), ..Default::default() }, Some(room_map()));
        // move the map so added voxels must be stored back in the world frame
        ws.rotate_yaw(30.0).unwrap();
        let total = ws.remaining();
        let model = ws.floor_model().unwrap();
        assert_eq!(model.storeys.len(), 1);
        let drawn = ws.modify(&Modify::Draw { floor: 0, path: vec![[1.0, 1.0], [2.0, 1.0]], width: 0.1, height: 1.0 }).unwrap();
        assert!(drawn.changed > 300, "{}", drawn.changed);
        assert_eq!(ws.remaining(), total + drawn.changed);
        // what was drawn sits on the floor, in the map frame, also after a round trip through the world frame
        let (_, points, _) = ws.visible_points();
        let new_points: Vec<_> = points.iter().filter(|p| (p[1] - 1.0).abs() < 0.08 && (0.9..2.1).contains(&p[0]) && p[2] > 0.06).collect();
        assert!(new_points.len() >= drawn.changed, "{} {}", new_points.len(), drawn.changed);
        ws.undo();
        assert_eq!(ws.remaining(), total);
        ws.redo();
        assert_eq!(ws.remaining(), total + drawn.changed);
        // erase it again: the floor under it stays
        let erased = ws.modify(&Modify::Erase { floor: 0, path: vec![[1.0, 1.0], [2.0, 1.0]], radius: 0.15, reach: ZEnd { z_end: Some(1.8), relative: true, full_column: false } }).unwrap();
        assert!(erased.changed >= drawn.changed, "{} {}", erased.changed, drawn.changed);
        let floor_left = ws.visible_points().1.iter().filter(|p| (p[1] - 1.0).abs() < 0.1 && (1.1..1.9).contains(&p[0])).count();
        assert!(floor_left >= 16 * 4, "{floor_left}");
        ws.undo();
        ws.undo();
        assert_eq!(ws.remaining(), total);
        // a polygon stands on the local floor, 1 m tall; it moves with the map
        let id = ws.add_prism(0, "desk", "no-go", vec![[1.0, 1.0], [2.0, 1.0], [2.0, 2.0], [1.0, 2.0]], 1.0, None, "user").unwrap();
        let prism = ws.session.annotations.prisms[0].clone();
        assert!((prism.base - 0.025).abs() < 0.05, "{}", prism.base);
        ws.update_annotation(&id, Some(&serde_json::json!({ "height": 1.5 }))).unwrap();
        assert_eq!(ws.session.annotations.prisms[0].height, 1.5);
        assert_eq!(ws.session.annotations.floors.len(), 1, "the storeys are named on first use");
        ws.add_view(SavedView { name: "F1 walls".into(), floor: 0, follow: true, z_min: 0.1, z_max: 1.8, ..Default::default() }).unwrap();
        ws.undo();
        assert!(ws.session.annotations.views.is_empty());
        ws.undo();
        ws.undo();
        assert!(ws.session.annotations.prisms.is_empty());
    }

    /// fill floor closes a hole in the floor as one undoable edit, and says so when there's no floor around to fit
    #[test]
    fn fill_floor_closes_a_hole() {
        let mut map = room_map();
        // a 40 cm square hole in the floor at (3, 3)
        let points: Vec<[f32; 3]> = map.points.iter().copied().filter(|p| !(p[2] < 0.05 && (2.8..3.2).contains(&p[0]) && (2.8..3.2).contains(&p[1]))).collect();
        map.normals = voxels::normals(&points, 0.18);
        map.removed = vec![false; points.len()];
        map.points = points;
        let mut ws = Workspace::new(Session { stage: "map".into(), ..Default::default() }, Some(map));
        let total = ws.remaining();
        let request: Modify = serde_json::from_value(serde_json::json!({ "tool": "fill_floor", "floor": 0, "path": [[3.0, 3.0]], "radius": 0.4 })).unwrap();
        let filled = ws.modify(&request).unwrap();
        assert_eq!(filled.changed, 8 * 8, "{filled:?}");
        assert_eq!(filled.label, "Fill floor (0.16 m²)");
        assert!(filled.detail.as_deref().is_some_and(|d| d.contains("0.0° tilt")), "{:?}", filled.detail);
        assert_eq!(ws.remaining(), total + 64);
        ws.undo();
        assert_eq!(ws.remaining(), total);
        let nowhere = ws.modify(&Modify::FillFloor { floor: 0, path: vec![[40.0, 40.0]], radius: 0.4 }).unwrap_err();
        assert!(nowhere.to_string().contains("no floor around the stroke"), "{nowhere}");
    }

    /// an erase removes what it covers in one stroke, adds nothing, and stays erased through undo / redo and a rebuild
    #[test]
    fn erase_outlives_a_rebuild() {
        let mut ws = Workspace::new(Session { stage: "map".into(), ..Default::default() }, Some(room_map()));
        ws.rotate_yaw(30.0).unwrap();
        let total = ws.remaining();
        let points_before = ws.map.as_ref().unwrap().points.len();
        // the two floating specks at (3.0, 1.0), 1.6 m up, in one click-sized stroke (map frame: the map turned 30°)
        let speck = ws.visible_points().1.into_iter().find(|p| p[2] > 1.6 && p[2] < 1.65).unwrap();
        let erased = ws.modify(&Modify::Erase { floor: 0, path: vec![[speck[0], speck[1]]], radius: 0.06, reach: ZEnd { z_end: Some(1.8), relative: true, full_column: false } }).unwrap();
        assert!(erased.changed >= 1, "{}", erased.changed);
        assert_eq!(ws.remaining(), total - erased.changed);
        assert_eq!(ws.map.as_ref().unwrap().points.len(), points_before, "erase never adds a voxel");
        assert_eq!(ws.session.erased.len(), erased.changed);
        ws.undo();
        assert!(ws.session.erased.is_empty());
        ws.redo();
        assert_eq!(ws.session.erased.len(), erased.changed);
        // "Generate" again: a fresh map of the same recording; what was erased stays erased
        let mut rebuilt = ws.clone();
        rebuilt.set_map(room_map());
        assert_eq!(rebuilt.carry_erased(), erased.changed);
        assert_eq!(rebuilt.remaining(), total - erased.changed);
        // the session (erased list included) survives its JSON on disk
        let reloaded: Session = serde_json::from_str(&serde_json::to_string(&ws.session).unwrap()).unwrap();
        assert_eq!(reloaded.erased, ws.session.erased);
    }

    #[test]
    fn annotations_follow_the_map_and_undo() {
        let mut ws = Workspace::new(Session { stage: "map".into(), ..Default::default() }, Some(room_map()));
        let id = ws.add_box("table", Box3::from_bounds([2.0, 3.0, 0.7], [3.2, 3.8, 0.8]), "user").unwrap();
        assert_eq!(ws.bounds().unwrap(), ([0.025, 0.025, 0.025], [5.975, 5.975, 2.525]));
        ws.add_point("door", [6.0, 1.0, 0.0], "agent").unwrap();
        ws.update_annotation(&id, Some(&serde_json::json!({ "label": "big table", "box": { "size": [1.3, 0.9, 0.2] } }))).unwrap();
        assert_eq!(ws.session.annotations.boxes[0].label, "big table");
        assert_eq!(ws.session.annotations.boxes[0].region.size, [1.3, 0.9, 0.2]);
        assert_eq!(ws.session.annotations.boxes[0].region.center, [2.6, 3.4, 0.75]);
        ws.rotate_yaw(90.0).unwrap();
        // the box rotated about the map's center (3, 3) with everything else
        let moved = ws.session.annotations.boxes[0].region;
        assert!((moved.center[0] - 2.6).abs() < 0.02 && (moved.center[1] - 2.6).abs() < 0.02, "{moved:?}");
        ws.undo();
        assert_eq!(ws.session.annotations.boxes[0].region.center, [2.6, 3.4, 0.75]);
        let (fit, used) = ws.fit_box(&Box3::from_bounds([1.5, 2.5, 0.1], [3.8, 4.2, 1.2])).unwrap();
        assert_eq!(used, 24 * 16);
        assert!((fit.center[2] - 0.75).abs() < 0.05);
        ws.update_annotation(&id, None).unwrap();
        assert!(ws.session.annotations.boxes.is_empty());
        assert!(ws.update_annotation("nope", None).is_err());
    }

    #[test]
    fn named_locations_stand_on_what_is_under_them() {
        let mut ws = Workspace::new(Session { stage: "map".into(), ..Default::default() }, Some(room_map()));
        let z = |ws: &Workspace, id: &str| ws.session.annotations.named_locations.iter().find(|l| l.id == id).unwrap().position[2];
        // on the floor plan: the floor (its top, 5 cm), or the table's top where the table is
        let floor = ws.add_named_location("Dock", &[1.0, 1.0], Some(0), Shown::ALL, None).unwrap();
        assert!((z(&ws, &floor) - 0.05).abs() < 1e-4, "{}", z(&ws, &floor));
        let table = ws.add_named_location("Table", &[2.5, 3.4], Some(0), Shown::ALL, None).unwrap();
        assert!((z(&ws, &table) - 0.8).abs() < 1e-4, "{}", z(&ws, &table));
        // in 3D: a click on a wall or on a speck in the air comes down to the floor under it
        let wall = ws.add_named_location("Wall", &[0.03, 2.0, 1.0], None, Shown::ALL, None).unwrap();
        assert!((z(&ws, &wall) - 0.05).abs() < 1e-4, "{}", z(&ws, &wall));
        let speck = ws.add_named_location("Speck", &[3.025, 1.025, 1.625], None, Shown::ALL, None).unwrap();
        assert!((z(&ws, &speck) - 0.05).abs() < 1e-4, "{}", z(&ws, &speck));
        // under the table's top, its floor
        let under = ws.add_named_location("Under", &[2.5, 3.4, 0.4], None, Shown::ALL, None).unwrap();
        assert!((z(&ws, &under) - 0.05).abs() < 1e-4, "{}", z(&ws, &under));
        // a table cut off by the view's max z isn't stood on: the floor under it is
        let cut = ws.add_named_location("Cut", &[2.6, 3.4], Some(0), Shown { surfaces: [-1.0, 0.5], floor: None }, None).unwrap();
        assert!((z(&ws, &cut) - 0.05).abs() < 1e-4, "{}", z(&ws, &cut));
        // in 3D on that table with the floor cut off by the min z, the table it is
        let on = ws.add_named_location("On", &[2.6, 3.5, 0.8], None, Shown { surfaces: [0.3, 2.0], floor: None }, None).unwrap();
        assert!((z(&ws, &on) - 0.8).abs() < 1e-4, "{}", z(&ws, &on));
        // a wall clicked with the floor below cut off: the click, not the hidden floor
        let high = ws.add_named_location("High", &[0.03, 2.0, 1.0], None, Shown { surfaces: [0.3, 2.0], floor: None }, None).unwrap();
        assert!((z(&ws, &high) - 1.0).abs() < 1e-4, "{}", z(&ws, &high));
        // dimos keeps them by name
        assert!(ws.update_annotation(&table, Some(&serde_json::json!({ "name": "Dock" }))).is_err());
    }

    #[test]
    fn named_points_on_a_plan_become_named_locations() {
        let mut session = Session { stage: "map".into(), ..Default::default() };
        session.annotations.plan_points = vec![
            crate::session::PlanPoint { id: "spot-1".into(), floor: 0, name: "Dock".into(), position: [2.5, 3.4] },
            crate::session::PlanPoint { id: "spot-2".into(), floor: 0, name: "Dock".into(), position: [1.0, 1.0] },
        ];
        let ws = Workspace::new(session, Some(room_map()));
        let a = &ws.session.annotations;
        assert!(a.plan_points.is_empty());
        let named: Vec<(&str, f32)> = a.named_locations.iter().map(|l| (l.name.as_str(), l.position[2])).collect();
        assert_eq!(named.len(), 2);
        assert_eq!((named[0].0, named[1].0), ("Dock", "Dock 2"));
        assert!((named[0].1 - 0.8).abs() < 1e-4 && (named[1].1 - 0.05).abs() < 1e-4, "{named:?}");
    }

    #[test]
    fn plans_and_plan_annotations() {
        let mut ws = Workspace::new(Session { stage: "map".into(), ..Default::default() }, Some(room_map()));
        assert!(ws.add_prism(5, "x", "no-go", vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]], 1.0, None, "user").is_err(), "no floor 5");
        let floors = ws.generate_plans(true, None, PlanOptions::default()).unwrap();
        assert_eq!(floors.len(), 1);
        assert_eq!(ws.session.plans.len(), 1);
        let (free, occupied, _) = ws.session.plans[0].counts();
        assert!(free > 5000 && occupied > 100, "{free} {occupied}");
        ws.add_prism(0, "Stairs", "keep-in", vec![[4.0, 4.0], [5.0, 4.0], [5.0, 5.0], [4.0, 5.0]], 1.0, None, "user").unwrap();
        ws.add_named_location("Dock", &[1.0, 1.0], Some(0), Shown::ALL, None).unwrap();
        assert_eq!(ws.session.annotations.prisms[0].kind, "keep-in");
        // already level with the floor at z = 0: levelling barely moves it
        ws.level().unwrap();
        let t = ws.session.transform;
        assert!(t.translation[2].abs() < 0.03 && t.rotation[3] > 0.9999, "{t:?}");
    }

    /// 6 x 4 m of floor rising from 0 to 1 m along x, with a wall at y = 0
    fn ramp_map() -> (MapData, impl Fn(f32) -> f32) {
        let at = |k: i32| (k as f32 + 0.5) * 0.05;
        let floor = |x: f32| x / 6.0;
        let snap = move |z: f32| at((z / 0.05).floor() as i32);
        let mut points = Vec::new();
        for i in 0..120 {
            for j in 0..80 {
                points.push([at(i), at(j), snap(floor(at(i)))]);
            }
            for k in 1..40 {
                points.push([at(i), at(0), snap(floor(at(i))) + k as f32 * 0.05]);
            }
        }
        let normals = voxels::normals(&points, 0.18);
        let n = points.len();
        (MapData { voxel_size: 0.05, points, normals, removed: vec![false; n], ..Default::default() }, floor)
    }

    #[test]
    fn a_zone_drawn_from_the_top_holds_a_ramp_whole() {
        let (map, floor) = ramp_map();
        let floor_points: Vec<[f32; 3]> = map.points.iter().filter(|p| p[1] > 0.1).copied().collect();
        let mut ws = Workspace::new(Session { stage: "map".into(), ..Default::default() }, Some(map));
        ws.generate_plans(true, None, PlanOptions::default()).unwrap();
        // the whole ramp, from its foot (x = 0.1) to its top (x = 5.9), 0.5 m tall over its highest floor
        let polygon = vec![[0.1, 0.5], [5.9, 0.5], [5.9, 3.5], [0.1, 3.5]];
        let id = ws.add_prism(0, "ramp", "no-go", polygon.clone(), 0.5, None, "user").unwrap();
        let zone = ws.session.annotations.prisms.iter().find(|p| p.id == id).unwrap().clone();
        let top = zone.base + zone.height;
        assert!(zone.base <= 0.05, "base {} (the ramp's foot is at {})", zone.base, floor(0.1));
        assert!(top >= 1.45, "top {top} (the ramp's top is at {})", floor(5.9));
        let inside: Vec<&[f32; 3]> = floor_points.iter().filter(|p| mapping::floor::inside_polygon([p[0], p[1]], &polygon)).collect();
        assert!(inside.len() > 5000, "{}", inside.len());
        for p in inside {
            assert!(p[2] >= zone.base - 0.03 && p[2] <= top, "{p:?} outside {}..{top}", zone.base);
        }
        // moving its corners onto the low half refits it to the floor there, keeping 0.5 m over the highest
        let low_half = vec![[0.1, 0.5], [3.0, 0.5], [3.0, 3.5], [0.1, 3.5]];
        ws.update_annotation(&id, Some(&serde_json::json!({ "polygon": low_half }))).unwrap();
        let moved = ws.session.annotations.prisms.iter().find(|p| p.id == id).unwrap().clone();
        assert!(moved.base <= 0.05 && (moved.base + moved.height - (floor(3.0) + 0.5)).abs() < 0.1, "{moved:?}");
        assert_eq!(moved.kind, "no-go");
    }

    #[test]
    fn old_areas_become_zones_of_their_kind() {
        let (map, _) = ramp_map();
        let area = crate::session::Area { id: "area-1".into(), floor: 0, name: "Stairs".into(), kind: "no-go".into(), polygon: vec![[1.0, 1.0], [5.0, 1.0], [5.0, 3.0], [1.0, 3.0]] };
        let session: Session = serde_json::from_value(serde_json::json!({ "stage": "map", "annotations": { "floors": [{ "index": 0, "name": "F1", "z": 0.0 }], "areas": [area] } })).unwrap();
        let ws = Workspace::new(session, Some(map));
        let annotations = &ws.session.annotations;
        assert!(annotations.areas.is_empty());
        let zone = &annotations.prisms[0];
        assert_eq!((zone.id.as_str(), zone.label.as_str(), zone.kind.as_str()), ("area-1", "Stairs", "no-go"));
        assert!(zone.base < 1.0 / 6.0 + 0.05 && zone.base + zone.height > 5.0 / 6.0 + 1.9, "{zone:?}");
        assert!(!serde_json::to_string(&ws.session).unwrap().contains("\"areas\""), "areas are never written again");
    }
}
