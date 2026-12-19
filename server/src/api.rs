//! Every Map Editor action as an HTTP endpoint (routes.rs): the page calls these, Desktop's agent calls the same ones
//! (listed in the served openapi.json and dimos.yaml's `provides:`). Session routes take a session id, or `current` for
//! the recording open in the page. Edits go through App::mutate (autosave, undo, a `session` event to every page), so
//! anyone's change shows up live. Errors are `{ "error": "..." }`. docs/api.md.
use crate::app::App;
use crate::probe::{find_objects, parse_box, parse_region};
use crate::routes::Routes;
use crate::workspace::{Modify, Region, Workspace};
use anyhow::Context;
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use mapping::voxels::Box3;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const TITLE: &str = "Map Editor";

/// the endpoints' API version (openapi.json's info.version): major = breaking, minor = added
pub const API_VERSION: &str = "1.0.0";

pub const WHEN: &str = "you need to build, clean or annotate a 3D map from a recording";

pub const DESCRIPTION: &str = "Map Editor: build, clean, annotate and save a 3D voxel map of a robot's recording, in the 'map' frame: meters, +z up, \
the floor of the main storey near z = 0 once levelled. Session routes take {id}: `current` is the recording open in the page. \
Workflow: GET api/view (where the user is looking + a labelled screenshot) or GET api/status (bounds, floors) -> query / find-objects to locate \
things by geometry -> fit-box for a tight box around what's in a rough region (add=true adds it). fit-box keeps the connected piece nearest the \
region's center, so center the rough region on the object you mean: a generous region is fine. Trust fit-box's extents over a screenshot. \
Edits are undoable (POST .../undo) and show up in the page immediately. A region is \"view\" (what the user sees now), \"all\", or a box \
{center:[x,y,z], size:[dx,dy,dz], yaw}.";

pub struct ApiError(StatusCode, String);

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(error: E) -> Self {
        let error = error.into();
        let message = format!("{error:#}");
        let status = if message.starts_with("no session") || message.starts_with("no annotation") || message.starts_with("no such") || message.starts_with("no recording is open") {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::BAD_REQUEST
        };
        ApiError(status, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

type Result<T> = std::result::Result<T, ApiError>;

/// A JSON body, lenient: no body (or no content-type, as an agent may send) is `{}`.
pub struct Body(pub Value);

impl<S: Send + Sync> FromRequest<S> for Body {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> std::result::Result<Self, ApiError> {
        let bytes = Bytes::from_request(request, state).await.map_err(|error| ApiError(StatusCode::BAD_REQUEST, error.to_string()))?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Body(json!({})));
        }
        serde_json::from_slice(&bytes).map(Body).map_err(|error| ApiError(StatusCode::BAD_REQUEST, format!("the body isn't JSON: {error}")))
    }
}

type Args = Query<HashMap<String, String>>;

/// What the page needs about a session: everything but the undo payloads, plus derived bits.
pub fn summary(app: &App, workspace: &Workspace) -> Value {
    let session = &workspace.session;
    let mut value = serde_json::to_value(session).unwrap_or_default();
    if let Some(object) = value.as_object_mut() {
        object.remove("undo");
        object.remove("redo");
        object.remove("plans");
        object.insert(
            "plans".into(),
            json!(session
                .plans
                .iter()
                .enumerate()
                .map(|(index, plan)| {
                    let (free, occupied, unknown) = plan.counts();
                    json!({ "index": index, "z": plan.z, "resolution": plan.resolution, "origin": plan.origin, "width": plan.width, "height": plan.height, "free": free, "occupied": occupied, "unknown": unknown })
                })
                .collect::<Vec<_>>()),
        );
        object.insert("undoLabel".into(), json!(session.undo.last().map(|e| e.label.clone())));
        object.insert("redoLabel".into(), json!(session.redo.last().map(|e| e.label.clone())));
        // asked each time, so a chmod / chown shows without reopening
        let writable = recording_writable(std::path::Path::new(&session.recording_path));
        object.insert("writable".into(), json!(writable));
        object.insert("writeFix".into(), json!(if writable { None } else { write_fix(std::path::Path::new(&session.recording_path)) }));
        object.insert("unsaved".into(), json!(session.revision != session.saved_revision));
        object.insert("voxels".into(), json!(workspace.remaining()));
        object.insert("mapVersion".into(), json!(workspace.map_version));
        object.insert("totalVoxels".into(), json!(workspace.map.as_ref().map_or(0, |m| m.points.len())));
        object.insert("voxelSize".into(), json!(workspace.map.as_ref().map(|m| m.voxel_size)));
        object.insert("bounds".into(), json!(workspace.bounds()));
        object.insert("job".into(), json!(app.job(&session.id)));
        object.insert("odometryPending".into(), json!(workspace.odometry_pending));
        object.insert("recordedMap".into(), json!(workspace.recorded_map));
        // the name the map is saved under, resolved (a session from before map names has none of its own)
        object.insert("mapName".into(), json!(session.map()));
        let history = &session.history;
        object.insert("history".into(), json!(history[history.len().saturating_sub(30)..]));
    }
    value
}

fn s(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}
fn n(description: &str) -> Value {
    json!({ "type": "number", "description": description })
}
fn b(description: &str) -> Value {
    json!({ "type": "boolean", "description": description })
}
fn int(description: &str) -> Value {
    json!({ "type": "integer", "description": description })
}
fn numbers(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "number" }, "description": description })
}
fn path_2d(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "array", "items": { "type": "number" } }, "description": description })
}
fn required(mut spec: Value) -> Value {
    spec["required"] = json!(true);
    spec
}

/// The endpoints as an OpenAPI 3.1 document: the served openapi.json, and dimos.yaml's `provides:`.
pub fn openapi() -> Value {
    routes().openapi(TITLE, API_VERSION, WHEN, DESCRIPTION)
}

pub fn routes() -> Routes<Arc<App>> {
    let session = json!({ "type": "string", "required": true, "description": "session id, or `current` (the recording open in the page)" });
    let box_schema = json!({
        "type": "object",
        "description": "an oriented box in map-frame meters",
        "properties": {
            "center": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3 },
            "size": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3, "description": "full extents along the box's x, y, z" },
            "yaw": { "type": "number", "description": "radians about +z (default 0)" }
        },
        "required": ["center", "size"]
    });
    let region = json!({ "description": "\"view\" (the user's current camera view), \"all\" (default), or a box {center, size, yaw}", "anyOf": [{ "type": "string", "enum": ["view", "all"] }, box_schema.clone()] });
    let with_id = |params: Value| {
        let mut params = params;
        params["id"] = session.clone();
        params
    };
    Routes::new()
        // the page and what's open
        .endpoint("GET", "api/status", "The open map, briefly: session id, recording, stage (raw = not built yet / map), odometryPending (a lidar + IMU recording with no odometry: why Generate runs dimSLAM first), recordedMap (the recording's own global_map stream, which POST .../generate/recorded-map makes the map without generating), voxel count, bounds, floors, annotation counts, running job, what can be undone, unsaved edits, recent history.", json!({ "session": s("session id (default: the recording open in the page)") }), status)
        .when("you need a quick summary of the open map before working on it")
        .role("context")
        .endpoint("GET", "api/state", "What the page loads: { active (the open session id, or null), session (its full state: annotations, plans, job, history...), last (when nothing is open: the session open before a restart, offered, not loaded), recordingsDir (Desktop's recordings folder) }. Only a recording opened since the server started is open.", json!({}), state)
        .when("you need to know which recording is open, or which was open last")
        .endpoint("POST", "api/open", "Open a recording (.mcap / .db) in the Map Editor: every open page switches to it (its saved map and edits come back). path = absolute path (Desktop's GET /gateways/desktop/recordings lists them) or relative to the recordings folder. Returns the session's full state (as GET api/sessions/{id}) at once: only the recording's index is read (an .mcap's summary, a .db's stream list). An .mcap with no summary (cut short) is read in the background as an open job (job: bytes read / total, ETA, cancel); GET api/sessions/{id}/generate answers 202 with it until it's done.", json!({ "path": required(s("the recording file")), "name": s("display name"), "id": s("Desktop's recording id"), "writable": b("false for a read-only folder: saving is refused, recordings are never copied (default true)"), "map": s("which of the recording's maps to open (GET api/maps lists them); a name it has no map under starts a new one. Default: its only map, or a new one when it has none or several") }), open)
        .when("you need to open a recording in the Map Editor")
        .endpoint("GET", "api/maps", "The maps a recording already holds (a recording can hold several of the same space): { maps: [{ name, savedAt, saved }], default (the name a new map would get), unindexed (an .mcap with no index: its maps can't be listed without reading all of it) }. Pass one of the names as POST api/open's `map`. Takes path= (absolute, or relative to the recordings folder).", json!({ "path": required(s("the recording file")) }), recording_maps)
        .when("you need to know which maps a recording already holds, before opening one")
        .endpoint("GET", "api/build-defaults", "The default map build options (voxelSize, loopClosure, rayTracing, every, maxRange, tfTolerance, worldFrame, cloudStream, ray, pgo), as an object POST .../build takes.", json!({}), |  | async { Json(json!(mapping::build::BuildOptions::default())) })
        .when("you want the default options before building a map")
        .endpoint("GET", "api/view", "What the user is looking at: camera position/target, the map-frame bounds of the visible voxels (visibleBounds), the selection, the page's ui (mode, tool, planFloor, look), and (screenshot=true, default) a screenshot of the 3D view with a 1 m grid, axis labels and annotation labels drawn on it (images[0]).", json!({ "screenshot": b("include a screenshot (default true)"), "topDown": b("screenshot from straight above the current target instead of the user's angle (the user's camera is restored after)"), "session": s("session id (default: the recording open in the page)") }), get_view)
        .when("you need to see what the user is looking at in the 3D view")
        .role("view")
        .endpoint("POST", "api/camera", "Move the user's camera (every open page) to look at a point in the map frame. Returns { ok: true }.", json!({ "target": required(numbers("the point to look at, [x, y, z] map-frame meters")), "distance": n("meters from the target"), "topDown": b("look straight down") }), camera)
        .when("you want to point the user's camera at a spot on the map")
        .endpoint("PATCH", "api/ui", "Change what the page shows (every open page follows; kept with the session): mode (3d | split | 2d), tool (select | erase | brush | line | straighten | fill_floor | polygon | places | annotate | clean | views), planFloor (the storey the 2D view works on), paletteOpen, floorOverlay, showPaths {corrected, raw, loops}, look {style: voxel | disc | square | splat, gradient, scale}, scope (view | region | all), slice ([zStart, zEnd] over the local floor). An unknown field is a 400. Returns { ok, applied }.", json!({ "mode": s("3d | split | 2d"), "tool": s("palette tool: select | erase | brush | line | straighten | fill_floor | polygon | places | annotate | clean | views"), "planFloor": int("storey index the 2D view works on"), "paletteOpen": b("show the tool palette"), "floorOverlay": b("draw the local floor model over the map"), "showPaths": json!({ "type": "object", "description": "which trajectories to draw: {corrected, raw, loops} booleans" }), "look": json!({ "type": "object", "description": "how voxels are drawn: {style: voxel | disc | square | splat, gradient, scale}" }), "scope": s("what the clean-up tools act on: view | region | all"), "slice": json!({ "type": "object", "description": "[zStart, zEnd] meters over the local floor" }) }), set_ui)
        .when("you need to switch the page's mode, tool or display options")
        // a session
        .endpoint("GET", "api/sessions/{id}", "A session's full state: recording, stage, build summary and options, transform, annotations, floor plans, job, history, undo/redo labels, unsaved, voxel counts, bounds.", with_id(json!({})), get_session)
        .when("you need every detail of a session's state")
        .endpoint("DELETE", "api/sessions/{id}", "Discard the working copy: its built map and edits (start over; the recording file is untouched). Returns { ok: true }.", with_id(json!({})), discard)
        .when("you want to throw away a session's map and edits and start over")
        .endpoint("GET", "api/sessions/{id}/paths", "The robot's trajectory in the map frame: { raw, corrected, loops } (loop closures as point pairs).", with_id(json!({})), paths)
        .when("you need the path the robot drove, raw or loop-closure corrected")
        .endpoint("POST", "api/sessions/{id}/build", "Start (re)building the global map from the recording (loop closure + ray tracing). A recording with a lidar + IMU and no odometry (status odometryPending set) gets dimSLAM first, in place (as POST .../generate/odometry): odometry on the tf and /dimslam_odometry, deskewed scans. Runs in the background: returns { job }; poll GET api/status (job) or watch the page. Every option is optional (GET api/build-defaults; nested ray / pgo / tfTolerance pass through too).", with_id(json!({ "voxelSize": n("voxel edge, meters"), "loopClosure": b("correct drift with loop closure (pose graph optimization)"), "rayTracing": b("ray trace the scans so free space clears what moved; false keeps every return, just voxelized"), "every": int("use every n-th scan (1 = all)"), "maxRange": n("ignore lidar returns farther than this, meters"), "cloudStream": s("the point cloud stream (default: the cloud stream with the most messages)"), "worldFrame": s("the fixed frame (default: world, map or odom, whichever places the clouds)") })), build)
        .when("you need to build or rebuild the 3D map from the recording")
        .endpoint("DELETE", "api/sessions/{id}/job", "Cancel the running job (build, preview, save, or a generation step). Returns { cancelled } (false when nothing was running).", with_id(json!({})), cancel)
        .when("you want to stop a running build, save or generation step")
        .endpoint("GET", "api/sessions/{id}/generate", "The generation steps for the open recording (202 + { job } while what they need is read in the background: an open job, or a big .mcap's tf in a read job or the preview's first stage; ask again when that job ends): what it has (image / CameraInfo streams, raw_april_tags and april_tags counts and marker ids, the tf tree analyzed: frames, which edges move, cloud streams and the default one to correct, the edge the correction would write, whether a corrected tf is in it and is stale, map_cloud / .pc2.lcm / .rrd), each step's defaults (and the marker dictionaries step 1 knows) and what each ran with last.", with_id(json!({})), generate_status)
        .when("you need to see which generation steps a recording has done and what each would run with")
        .endpoint("POST", "api/sessions/{id}/generate/odometry", "Step 0, dimSLAM, in the background, for a lidar + IMU recording with no odometry whose lidar nothing in tf moves (GET .../generate odometry.needed): dimSLAM's filter over the lidar and the IMU (its prefix's, else the only one; accelerations in m/s² or g, told apart by their norm; the lidar → IMU extrinsic from tf when it connects them, else a Mid-360's), written into the recording in place: odom → <the lidar tree's root> on the tf, /dimslam_odometry, and in an .mcap the scans deskewed by their point times on /dimslam_lidar (derived_from the raw lidar, which the later steps then use). The tags / tf / global-map steps take estimateOdometry: true to run it first.", with_id(json!({})), generate_odometry)
        .when("you need odometry for a lidar + IMU recording that has none, before correcting its tf or building its map")
        .endpoint("POST", "api/sessions/{id}/generate/tags", "Step 1, fiducial markers from images, in the background: every image of the camera stream through the marker detector (an AprilTag family or an OpenCV ArUco dictionary, by its OpenCV name: DICT_APRILTAG_36h11 by default, DICT_4X4_50 .. DICT_7X7_1000, DICT_ARUCO_ORIGINAL, ...; 10 cm; posed with the recording's CameraInfo), written into the recording: raw_april_tags (every glimpse with its quality diagnostics) and/or april_tags (gated, grouped per marker visit). Options (all optional): raw, grouped, cameraStream, cameraInfoStream, markerLength, dictionary, exclude (marker ids left out of the grouped stream), every, gates {...}, grouping {...}.", with_id(json!({ "raw": b("write raw_april_tags (default true)"), "grouped": b("write april_tags (default true)"), "cameraStream": s(""), "cameraInfoStream": s(""), "markerLength": n("m"), "dictionary": s("OpenCV name: DICT_APRILTAG_36h11 (default) | DICT_APRILTAG_36h10 | _25h9 | _16h5 | DICT_4X4_50 .. DICT_7X7_1000 | DICT_ARUCO_ORIGINAL | DICT_ARUCO_MIP_36h12"), "exclude": numbers("marker ids on moving things"), "estimateOdometry": b("run dimSLAM first when the recording needs it (step 0)") })), generate_tags)
        .when("you need AprilTag or ArUco marker sightings (raw or grouped per marker) written into a recording")
        .endpoint("POST", "api/sessions/{id}/generate/tf", "Step 2, a corrected tf tree, in the background: loop closure over the trajectory of a point cloud's sensor, written into the recording's tf as the edge above the odometry (grandparent → parent, e.g. world → odom; replaced if it's there). quality pipeline (default) = AprilTag PGO when a tag is seen again tagRevisitGapS (60) s after it was left, else GSC, then icp_stitch's ICP stitching from that start, all in process (the report's start and startReason say which and why); fast = the app's loop closure; high = the icp_stitch tool. useTags adds AprilTag landmarks (runs step 1 first when the recording has no raw_april_tags). Options: cloudStream, sensorFrame (for a cloud in its tree's root frame), grandparent (name when there's none, default world), useTags, excludeTags, quality, stitch {closureSpacing, icpRadiusM, icpMinDtS, ...}, rateHz.", with_id(json!({ "cloudStream": s("default: the scans whose frame moves, nearest the root of the biggest tree"), "sensorFrame": s(""), "grandparent": s(""), "useTags": b(""), "excludeTags": numbers(""), "quality": s("pipeline (default) | fast | high"), "stitch": json!({ "type": "object" }), "estimateOdometry": b("run dimSLAM first when the recording needs it (step 0)") })), generate_tf)
        .when("you need a loop-closure-corrected tf tree written into a recording")
        .endpoint("POST", "api/sessions/{id}/generate/global-map", "Step 3, the global map, in the background: built through the corrected tf (useCorrectedTf, default true: runs step 2 first when the recording has none) with ray tracing, decimated, written into the recording as map_cloud (one cloud, stamped when written: dimos relocalization's premap) and beside it as <name>_map_cloud.pc2.lcm; it becomes the map in the editor. Options: useCorrectedTf, build {voxelSize, rayTracing, ray {...}, ...}, decimation {voxel, removeOutliers, neighbors, stdRatio}, rrd {enabled, streams [{name, enabled, hz}], map, tags, trajectory} (an .rrd beside the recording).", with_id(json!({ "useCorrectedTf": b("default true"), "build": json!({ "type": "object" }), "decimation": json!({ "type": "object" }), "rrd": json!({ "type": "object" }), "estimateOdometry": b("run dimSLAM first when the recording needs it (step 0)") })), generate_global)
        .when("you need the corrected global map built and written into a recording")
        .endpoint("POST", "api/sessions/{id}/generate/colors", "Camera colors, in the background, after loop closure: every Nth frame of the color camera (cameraStream / cameraInfoStream, default the one named like a color camera and its CameraInfo) placed by tf through the corrected edge at the frame's time, projected onto the map's voxels with a depth buffer per frame (a voxel behind a nearer surface takes nothing from that frame), each voxel's color the average of the frames that saw it; voxels no frame saw stay uncolored. The map's voxels and the written global map (map_cloud, its .pc2.lcm) take the colors as PCL's packed rgb field, and the 3D view's camera color mode shows them. When the editor's map isn't the global map built through the recording's current corrected tf, step 3 runs first with the colors (and step 2 before it when the recording has none). Options: cameraStream, cameraInfoStream, every (default 3), maxRange (m, default 6), minRange (m, default 0.3); global {...} (step 3's options when it has to run).", with_id(json!({ "cameraStream": s("image stream (default: the color camera)"), "cameraInfoStream": s("its CameraInfo stream (default: found from its name)"), "every": int("use every Nth frame (default 3)"), "maxRange": n("m (default 6)"), "minRange": n("m (default 0.3)"), "global": json!({ "type": "object" }) })), generate_colors)
        .when("you need the map's voxels colored from the robot's camera, after loop closure")
        .endpoint("POST", "api/sessions/{id}/generate/premap", "Step 4, a GSC premap, in the background: what GSC (dimos's gsc_pgo) needs to relocalize on this map and keep solving it, written into the recording under the map's name (see schema.md, GSC premap). GSC's keyframes over a lidar and its odometry (cloudStream, default the tf step's; odometryStream, default the Odometry whose child frame is the cloud's frame; made by GSC's own keyframing in its body frame bodyFrame, default base_link: every 0.5 m / 10 deg, scans gathered to 2000 points at 0.1 m voxels), each placed by the corrected tf (runs step 2 first when the recording has none; tf = its options then): map/<name>/keyframes (body-frame clouds), keyframe_poses, odometry_edges and loop_edges (nav_msgs.Odometry keyframe/i -> keyframe/j with covariance; loops found by the Map Editor's loop closure at the solved poses), scan_context (GSC's Scan Context descriptor + ring key per keyframe, GSC's own crate) and landmarks (each grouped AprilTag sighting placed in the map, a gsc_msgs.LocationConstraint to apriltag/<id>).", with_id(json!({ "cloudStream": s("the lidar GSC reads (default: the tf step's)"), "odometryStream": s("the Odometry GSC reads (default: the one whose child frame is the cloud's frame)"), "bodyFrame": s("GSC's body frame (base_link): odometry and clouds are moved into it through the static tf"), "keyframeDistanceM": n("GSC keyframe_min_distance_meters (0.5)"), "keyframeRotationDeg": n("GSC keyframe_min_rotation_degrees (10)"), "aggregatePoints": n("GSC auto_aggregate_cloud_size (2000)"), "voxelM": n("GSC submap_resolution (0.1)"), "dropReseenPoints": b("GSC drop_reseen_points (true)"), "scanContext": json!({ "type": "object", "description": "{ rings, sectors, maxRangeM (0 = from the first keyframe), lidarHeightM, scanReachShare, topK, matchThreshold }: GSC's scan_context_* config" }), "landmarkPrefix": s("landmark name prefix (apriltag/)"), "tf": json!({ "type": "object", "description": "the tf step's options, when it has to run first" }) })), generate_premap)
        .when("you need a GSC premap (keyframes, pose graph, scan context, AprilTag landmarks) written into a recording, for GSC to relocalize on its map")
        .endpoint("POST", "api/sessions/{id}/generate/recorded-map", "Skip Generate: the newest message of the recording's own global_map PointCloud2 (status recordedMap: dimos's global_map stream, /global_map or <namespace>/global_map) becomes the map, in its own frame, in the background. A voxel map keeps its points (its spacing is the voxel size); a denser cloud is thinned to 5 cm. Nothing is written into the recording. Options: stream (default: recordedMap), voxelSize (m; thin to it).", with_id(json!({ "stream": s("the cloud stream to take the newest message of (default: the recording's global_map)"), "voxelSize": n("thin the map to this voxel, meters (default: keep a voxel map as it is)") })), generate_recorded)
        .when("the recording already has a global_map and you want it as the map without generating one")
        .endpoint("POST", "api/sessions/{id}/op", "Clean up or crop (undoable). op: floating (small disconnected clusters; params.minVoxels, default 30), outliers (statistical; params.neighbors default 20, params.stdRatio default 2), floor (the floor surface; params.thickness), walls (vertical surfaces; params.minHeight, default 0.3), keepWalls (everything but walls), cropOutside (keep only a box region), deleteInside (remove a box region), cropHeight (keep params.zMin..params.zMax). Returns { label, changed (voxels removed), remaining }; preview=true only counts (and adds preview: the points it would remove).", with_id(json!({ "op": required(s("floating | outliers | floor | walls | keepWalls | cropOutside | deleteInside | cropHeight")), "region": region.clone(), "params": json!({ "type": "object", "description": "the op's tunables: minVoxels, neighbors, stdRatio, thickness, minHeight, zMin, zMax (see above)" }), "preview": b("only count what it would remove, change nothing") })), op)
        .when("you need to remove noise, floor, walls or a region from the map")
        .endpoint("POST", "api/sessions/{id}/transform", "Orient the map (undoable; annotations move with it): kind=rotate spins it about +z through its center by degrees; kind=level tilts it so the main floor is flat at z = 0; kind=set sets the transform {translation, rotation (x,y,z,w)}. Returns { ok: true }.", with_id(json!({ "kind": required(s("rotate | level | set")), "degrees": n("for rotate: degrees about +z"), "transform": json!({ "type": "object", "description": "for set: {translation [x, y, z], rotation [x, y, z, w]}" }) })), transform)
        .when("you need to rotate, level or reposition the map")
        .endpoint("GET", "api/sessions/{id}/floor", "The local floor per storey: { mapVersion, cell, origin, width, height, storeys: [{ level, band, heights (a grid, null = unknown), measured }] }.", with_id(json!({})), floor)
        .when("you need the floor height at places on each storey")
        .endpoint("PUT", "api/sessions/{id}/slice", "Set (undoable) the slicer's view: { zMin, zMax, yaw, xMin, xMax, yMin, yMax } in map meters, or null / {} to clear it. Returns { ok: true }.", with_id(json!({ "zMin": n("bottom of the slice, m"), "zMax": n("top of the slice, m"), "yaw": n("radians"), "xMin": n("m, along the slice's yawed x"), "xMax": n("m, along the slice's yawed x"), "yMin": n("m, along the slice's yawed y"), "yMax": n("m, along the slice's yawed y") })), set_slice)
        .when("you want to show only a slab or box of the map")
        .endpoint("PUT", "api/sessions/{id}/map-name", "Set the name the map is saved under inside the recording: every stream of it goes under that name (map/<name>/voxels, map/<name>/cloud, map/<name>/named_locations, ... in an .mcap; map_<name>_voxels, ... in a .db) and its tf frame is map/<name>. It has to be a plain identifier (a letter, then letters, digits and underscores) and is never silently changed into one. Returns { mapName }.", with_id(json!({ "name": required(s("the map's name, e.g. v1")) })), set_map_name)
        .when("you want to save the map under a name of its own (a recording can hold several)")
        .endpoint("GET", "api/sessions/{id}/alignment", "The suggested yaw (radians) that lines the walls up with x and y: { yaw }.", with_id(json!({})), alignment)
        .when("you need the rotation that squares the walls to the axes")
        .endpoint("POST", "api/sessions/{id}/modify", "Brush edits on a storey (undoable), map-frame x, y meters. tool=erase: remove what stands on the floor along path [[x, y], ...] of radius, up to zEnd (m over the local floor when relative, default 1.8; fullColumn = everything up to the next storey): every voxel in the columns the brush touches goes but the floor (a lone speck goes in one click), nothing is added. tool=draw: add voxels along path of width (default 0.1) up to height (default 1 m). tool=straighten: replace a noisy wall along from..to (width band, default 0.4; up to zEnd, default 2.5) with one straight slab (thickness = the wall's own unless given). tool=fill_floor: fill the holes in the floor along path of radius (default 0.5): a plane is fit (RANSAC + least squares) to the floor's top surface within 1.5 m of the stroke, so a tilted floor or ramp is followed and furniture tops are ignored; every brushed column with no floor near the plane and nothing standing on it (a wall, furniture) gets the surrounding floor's thickness of voxels on it; an error when there's too little floor around to fit. Returns { label, changed, remaining } (fill_floor also detail: the plane's z, tilt, thickness).", with_id(json!({ "tool": required(s("erase | draw | straighten | fill_floor")), "floor": required(int("storey index")), "path": path_2d("erase/draw/fill_floor: [[x, y], ...]"), "radius": n("erase/fill_floor: brush radius, m"), "width": n("draw/straighten: band width, m"), "height": n("draw: wall height, m"), "from": numbers("straighten: [x, y]"), "to": numbers("straighten: [x, y]"), "thickness": n("straighten: slab thickness, m"), "zEnd": n("erase/straighten: how high it reaches, m (erase default 1.8, straighten 2.5)"), "relative": b("zEnd over the local floor (default true)"), "fullColumn": b("erase/straighten: reach up to the next storey, ignoring zEnd") })), modify)
        .when("you need to erase, draw, straighten walls or fill holes in a floor")
        .endpoint("GET", "api/sessions/{id}/annotations", "Every annotation, by kind: boxes, planes, points, floors, namedLocations (dimos's named locations), prisms (zones: no-go / keep-in polygons with a height), views (saved 2D views), the slice; each with its id.", with_id(json!({})), list_annotations)
        .when("you need the labelled boxes, points, zones or views on the map")
        .endpoint("POST", "api/sessions/{id}/annotations", "Add an annotation (undoable). type=box {label, box}; plane {label, center, normal, size [w, h]}; point {label, position}; namedLocation {name, position [x, y, z], or [x, y] with floor} (one of dimos's named locations, the premap module's: unique by name, written into the recording on Save; it stands on the top of what is at or under the point, the floor or a table, box or shelf, never in the air; shown {surfaces: [zMin, zMax], floor?} limits that to the heights a view draws; yaw: the heading to face on arrival, radians about +z, none for any; PATCH {yaw} sets or (null) clears it); planPoint {floor, name, position [x, y]} (the same, from a floor plan); prism {floor, label, kind (\"no-go\" = navigation stays out, \"keep-in\" = navigation stays inside; default no-go), polygon [[x, y], ...], height (default 1), base?} (a zone: a polygon drawn from the top standing from the lowest floor inside it to height over the highest, so a ramp or step under it is inside it whole; with base, from base up by height; moving its corners refits it); area = a prism named by name (areas are zones now); view {name, floor, zMin, zMax, center?, follow} (a saved 2D view). label and name stand in for each other. source: who made it (default user; pass \"agent\"). Returns { id }.", with_id(json!({ "type": required(s("box | plane | point | namedLocation | planPoint | area | prism | view")), "label": s("box / plane / point / prism label"), "name": s("namedLocation / planPoint / area / view"), "box": box_schema.clone(), "center": numbers("plane: [x, y, z]; view: [x, y]"), "normal": numbers("plane: [x, y, z]"), "size": numbers("plane: [w, h]"), "position": numbers("point: [x, y, z]; namedLocation: [x, y, z], or [x, y] with floor; planPoint: [x, y]"), "floor": int("storey index"), "kind": s("prism kind: no-go | keep-in"), "polygon": path_2d("[[x, y], ...]"), "height": n("prism: m over the highest floor inside it (default 1); with base, m over base"), "base": n("prism: z of its bottom (default: the lowest floor inside it)"), "yaw": n("namedLocation: heading to face on arrival, radians about +z (default none)"), "zMin": n("view: m (default 0.1)"), "zMax": n("view: m (default 1.8)"), "follow": b("view: z over the local floor (default true)"), "source": s("user | agent") })), add_annotation)
        .when("you want to label an object, place, zone or view on the map")
        .endpoint("PATCH", "api/sessions/{id}/annotations/{annotation}", "Change an annotation's fields by id (undoable; the body is merged into it), e.g. {\"label\": \"desk\"} or {\"box\": {\"center\": [..], \"size\": [..], \"yaw\": 0}}. Returns { ok: true }.", with_id(json!({ "annotation": required(s("annotation id")) })), patch_annotation)
        .when("you need to rename, move or resize an annotation")
        .endpoint("DELETE", "api/sessions/{id}/annotations/{annotation}", "Delete an annotation by id (undoable). Returns { ok: true }.", with_id(json!({ "annotation": required(s("annotation id")) })), delete_annotation)
        .when("you want to remove an annotation")
        .endpoint("POST", "api/sessions/{id}/fit-box", "The tightest oriented box around the non-floor voxels inside a rough box. Pass a generous region; the result hugs the object. Returns { box, voxels }; add=true also adds it as a box annotation (label, default \"object\"; source default agent) and returns its id.", with_id(json!({ "box": required(box_schema.clone()), "label": s("for add (default \"object\")"), "add": b("also add the fitted box as an annotation") })), fit_box)
        .when("you need a tight box around an object in a rough region")
        .endpoint("POST", "api/sessions/{id}/query", "Probe the map: { count (voxels in the region), min / max corner, horizontalSurfaceVoxels, verticalSurfaceVoxels, sample (up to limit positions) }.", with_id(json!({ "region": region.clone(), "limit": int("sample size (default 40)") })), query)
        .when("you need to know what voxels are in a region")
        .endpoint("POST", "api/sessions/{id}/find-objects", "Clusters of voxels standing on the floor (things like furniture) in a region: { objects: [{ box (tight), voxels, heightAboveFloor, footprint [x, y] }] }, largest first, at most 60. Floor, ceiling and walls are excluded. A good first step for 'box every chair'.", with_id(json!({ "region": region.clone(), "minVoxels": int("smallest cluster kept (default 25)"), "maxHeight": n("ignore clusters taller than this above the floor (m), default 2") })), find)
        .when("you need to find furniture or other objects on the floor")
        .endpoint("POST", "api/sessions/{id}/plans", "Make 2D floor plans (occupancy: walls/furniture vs free floor) from the 3D map (undoable), one per storey when multiFloor (default true), optionally at explicit floor heights. Returns { floors: [{ index, name, z }] }; GET .../plans/{floor} gives each.", with_id(json!({ "multiFloor": b("one plan per storey (default true)"), "levels": numbers("floor heights (m); default: found from the map"), "options": json!({ "type": "object", "description": "{resolution (m per pixel, default 0.05), obstacleMin (0.15), obstacleMax (1.8), floorBand (0.12)}: meters over the floor" }) })), plans)
        .when("you need 2D floor plans made from the 3D map")
        .endpoint("GET", "api/sessions/{id}/plans/{floor}", "A floor plan (images[0]: white free, black occupied, grey unknown; +y up) with its z, origin, resolution, width, height and pixelToMeters so pixels map to meters, plus the named locations standing on that floor and its zones (prisms). `{floor}.png` is the bare image.", with_id(json!({ "floor": required(s("storey index (or `N.png` for the bare image)")) })), plan)
        .when("you need to see a floor plan or map its pixels to meters")
        .endpoint("POST", "api/sessions/{id}/undo", "Undo the last edit (anyone's). Returns { undone: its label, or null }.", with_id(json!({})), undo)
        .when("you want to undo the last edit")
        .endpoint("POST", "api/sessions/{id}/redo", "Redo the last undone edit. Returns { redone: its label, or null }.", with_id(json!({})), redo)
        .when("you want to redo an edit you undid")
        .endpoint("POST", "api/sessions/{id}/save", "Write the map and every annotation into the recording file (a background job, in place: an .mcap gets the new messages appended, nothing is copied; a recording in a read-only folder is refused). Returns { job }.", with_id(json!({})), save)
        .when("you need to save the map and annotations into the recording")
        .endpoint("POST", "api/sessions/{id}/upload", "Upload the recording to Dimensional cloud through Desktop's upload queue (Desktop's /gateways/dimos/cloud/uploads shows progress; it waits for a login if there is none). Returns { upload }; with unsaved edits and saveFirst (default true) it saves into it first and returns { job, note }, queueing the upload when the save finishes. 503 when not started by Desktop.", with_id(json!({ "saveFirst": b("save unsaved edits into the recording first (default true)") })), upload)
        .when("you want to upload the recording to Dimensional cloud")
        // the page's plumbing: binary map data, its reports (events reach it over zenoh: desktop::spawn_relay)
        .plumbing("GET", "api/sessions/{id}/points.bin", points)
        .plumbing("GET", "api/sessions/{id}/colors.bin", colors)
        .plumbing("GET", "api/sessions/{id}/preview.bin", preview)
        .plumbing("PUT", "api/sessions/{id}/view", report_view)
        .plumbing("POST", "api/captures/{request}", capture)
        .plumbing("GET", "api/browse", browse)
        .plumbing("GET", "openapi.json", || async { Json(openapi()) })
}

/// `PUT api/import?path=<abs path>`: a recording dropped on the page that Desktop doesn't have, streamed into the
/// path Desktop's `POST /gateways/desktop/recordings` handed out (inside the recordings folder, not there yet), through a partial
/// file. Not an action: the page's plumbing for drag and drop.
pub fn import_router() -> axum::Router<Arc<App>> {
    axum::Router::new().route("/api/import", axum::routing::put(import))
}

async fn import(State(app): State<Arc<App>>, Query(args): Args, body: axum::body::Body) -> Result<Json<Value>> {
    use http_body_util::BodyExt;
    use tokio::io::AsyncWriteExt;
    let path = std::path::PathBuf::from(args.get("path").context("path is required")?);
    dimos_recording::format_of(&path)?;
    let folder = std::fs::canonicalize(&app.recordings_dir).context("the recordings folder")?;
    let parent = path.parent().and_then(|p| std::fs::canonicalize(p).ok()).context("no such folder")?;
    if !path.is_absolute() || !parent.starts_with(&folder) {
        return Err(ApiError(StatusCode::BAD_REQUEST, format!("{} isn't in the recordings folder", path.display())));
    }
    if path.exists() && std::fs::metadata(&path).map_or(true, |m| m.len() > 0) {
        return Err(ApiError(StatusCode::CONFLICT, format!("{} is already there", path.display())));
    }
    let partial = path.with_extension(format!("{}.partial", path.extension().and_then(|e| e.to_str()).unwrap_or("")));
    let mut file = tokio::fs::File::create(&partial).await.context("creating the file")?;
    let mut body = body;
    let mut size = 0u64;
    let outcome: anyhow::Result<()> = async {
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.map_err(|e| anyhow::anyhow!("{e}"))?.into_data() {
                size += data.len() as u64;
                file.write_all(&data).await?;
            }
        }
        file.flush().await?;
        Ok(())
    }
    .await;
    drop(file);
    if let Err(error) = outcome {
        let _ = std::fs::remove_file(&partial);
        return Err(error.into());
    }
    std::fs::rename(&partial, &path).context("finishing the file")?;
    Ok(Json(json!({ "path": path, "size": size })))
}

/// `GET api/browse?dir=<path>`: a folder's subfolders and recordings (.db / .mcap), for the page's "Browse files"
/// (a browser can't hand over a file's path). `dir` defaults to $HOME and takes `~`; a recording's path lists its folder
/// with it `selected`. Page plumbing: an agent opens a path with POST api/open.
async fn browse(Query(args): Args) -> Result<Json<Value>> {
    let dir = args.get("dir").cloned().unwrap_or_default();
    Ok(Json(blocking(move || browse_dir(&dir)).await?))
}

fn browse_dir(dir: &str) -> anyhow::Result<Value> {
    use std::path::PathBuf;
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()));
    let path = match dir.trim() {
        "" | "~" => home.clone(),
        typed => typed.strip_prefix("~/").map_or_else(|| PathBuf::from(typed), |rest| home.join(rest)),
    };
    anyhow::ensure!(path.is_absolute(), "{} isn't an absolute path", path.display());
    let (folder, selected) = if path.is_file() {
        dimos_recording::format_of(&path)?;
        (path.parent().map(PathBuf::from).unwrap_or_default(), path.file_name().map(|n| n.to_string_lossy().to_string()))
    } else {
        (path.clone(), None)
    };
    let folder = std::fs::canonicalize(&folder).with_context(|| format!("no such folder: {}", folder.display()))?;
    let mut entries: Vec<Value> = std::fs::read_dir(&folder)
        .with_context(|| format!("can't read {}", folder.display()))?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            // follows a symlink: a linked folder is a folder
            let meta = std::fs::metadata(&path).ok()?;
            let is_dir = meta.is_dir();
            if name.starts_with('.') || (!is_dir && dimos_recording::format_of(&path).is_err()) {
                return None;
            }
            let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
            // the Generate steps write into the recording (and beside it): its folder must take writes too
            let writable = can_write(&path) && (is_dir || can_write(&folder));
            Some(json!({ "name": name, "path": path, "isDir": is_dir, "size": if is_dir { 0 } else { meta.len() }, "modified": modified, "writable": writable }))
        })
        .collect();
    // folders by name, then recordings newest first
    entries.sort_by(|a, b| {
        let is_dir = |e: &Value| e["isDir"].as_bool().unwrap_or(false);
        let name = |e: &Value| e["name"].as_str().unwrap_or("").to_lowercase();
        let modified = |e: &Value| e["modified"].as_f64().unwrap_or(0.0);
        is_dir(b).cmp(&is_dir(a)).then_with(|| if is_dir(a) { name(a).cmp(&name(b)) } else { modified(b).total_cmp(&modified(a)) })
    });
    Ok(json!({ "dir": folder, "parent": folder.parent(), "home": home, "selected": selected, "entries": entries }))
}

/// Whether the steps and Save can write into this recording: the file, and a .db's folder too (sqlite's journal goes beside it).
pub fn recording_writable(path: &std::path::Path) -> bool {
    let db = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("db"));
    can_write(path) && (!db || path.parent().is_some_and(can_write))
}

/// The command that lets this user write a read-only recording: chown when another user (root) owns it, else chmod.
fn write_fix(path: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let owner = std::fs::metadata(path).ok()?.uid();
    let quoted = format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
    if owner != unsafe { libc::getuid() } {
        let user = std::env::var("USER").unwrap_or_else(|_| "$(id -un)".into());
        Some(format!("sudo chown {user} {quoted} && chmod u+w {quoted}"))
    } else {
        Some(format!("chmod u+w {quoted}"))
    }
}

/// whether this process may write `path` (its permissions for this user, not just the mode bits)
fn can_write(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0)
}

fn bool_arg(args: &HashMap<String, String>, name: &str, default: bool) -> bool {
    args.get(name).map_or(default, |value| value != "false" && value != "0")
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> Result<T> {
    Ok(tokio::task::spawn_blocking(work).await??)
}

/// `current` (or empty) → the session the page has open.
fn session(app: &App, id: &str) -> anyhow::Result<(String, Arc<Mutex<Workspace>>)> {
    if id.is_empty() || id == "current" {
        app.target(None)
    } else {
        Ok((id.to_string(), app.require(id)?))
    }
}

fn edit<T: Send + 'static>(app: &Arc<App>, id: String, change: impl FnOnce(&mut Workspace) -> anyhow::Result<T> + Send + 'static) -> impl std::future::Future<Output = Result<T>> {
    let app = app.clone();
    blocking(move || app.mutate(&id, change))
}

async fn status(State(app): State<Arc<App>>, Query(args): Args) -> Result<Json<Value>> {
    let (id, workspace) = session(&app, args.get("session").map_or("", String::as_str))?;
    let summary = summary(&app, &workspace.lock().unwrap());
    let annotations = &summary["annotations"];
    let count = |kind: &str| annotations[kind].as_array().map_or(0, |a| a.len());
    Ok(Json(json!({
        "session": id,
        "recording": summary["recordingPath"],
        "stage": summary["stage"],
        "voxels": summary["voxels"],
        "voxelSize": summary["voxelSize"],
        "bounds": summary["bounds"],
        "floors": annotations["floors"],
        "counts": { "boxes": count("boxes"), "planes": count("planes"), "points": count("points"), "prisms": count("prisms"), "views": count("views") },
        "plans": summary["plans"].as_array().map_or(0, |a| a.len()),
        "job": summary["job"],
        "postProcess": summary["postProcess"],
        "recordedMap": summary["recordedMap"],
        "canUndo": summary["undoLabel"],
        "unsaved": summary["unsaved"],
        "recent": summary["history"],
    })))
}

async fn state(State(app): State<Arc<App>>) -> Result<Json<Value>> {
    // only a recording opened since the server started: a fresh start asks for one (the last is offered, not loaded)
    let active = app.active.lock().unwrap().clone();
    let session = match &active {
        Some(id) => app.workspace(id)?.map(|w| summary(&app, &w.lock().unwrap())),
        None => None,
    };
    let last = match &active {
        Some(_) => None,
        None => app.store.last_open().and_then(|id| app.store.load(&id).ok().flatten()),
    };
    let last = last.map(|s| json!({ "id": s.id, "name": s.name, "recordingId": s.recording_id, "path": s.recording_path, "writable": s.writable, "stage": s.stage }));
    Ok(Json(json!({ "active": active, "session": session, "last": last, "recordingsDir": app.recordings_dir })))
}

/// A recording's path as given: absolute, or relative to the recordings folder.
fn resolve_recording(app: &Arc<App>, path: &str) -> Result<std::path::PathBuf> {
    let path = path.trim();
    if path.is_empty() {
        return Err(anyhow::anyhow!("path is required").into());
    }
    Ok(if std::path::Path::new(path).is_absolute() { std::path::PathBuf::from(path) } else { app.recordings_dir.join(path) })
}

/// `GET api/maps?path=<recording>`: which maps the recording holds, for the page's picker (App::maps_of).
async fn recording_maps(State(app): State<Arc<App>>, Query(args): Args) -> Result<Json<Value>> {
    let path = resolve_recording(&app, args.get("path").map_or("", String::as_str))?;
    Ok(Json(blocking(move || App::maps_of(&path)).await?))
}

async fn open(State(app): State<Arc<App>>, Body(body): Body) -> Result<Json<Value>> {
    let path = resolve_recording(&app, body["path"].as_str().context("path is required")?)?;
    let path = path.display().to_string();
    let id = body["id"].as_str().unwrap_or_default().to_string();
    let name = body["name"].as_str().unwrap_or_default().to_string();
    let map = body["map"].as_str().map(str::trim).filter(|m| !m.is_empty()).map(str::to_string);
    // the steps write into the file itself: a writable folder isn't enough (a recording root made is read-only to us)
    let writable = body["writable"].as_bool().unwrap_or(true) && recording_writable(std::path::Path::new(&path));
    let app2 = app.clone();
    let workspace = blocking(move || app2.open(&id, &path, &name, writable, map.as_deref())).await?;
    let value = summary(&app, &workspace.lock().unwrap());
    // every open page follows (the one that asked already has it)
    app.emit(json!({ "type": "opened", "id": value["id"] }));
    Ok(Json(value))
}

async fn get_view(State(app): State<Arc<App>>, Query(args): Args) -> Result<Json<Value>> {
    let (_, workspace) = session(&app, args.get("session").map_or("", String::as_str))?;
    let view = workspace.lock().unwrap().session.view.clone();
    let mut result = json!({
        "camera": view.get("camera"),
        "visibleBounds": view.get("visibleBounds"),
        "selected": view.get("selected"),
        "ui": view.get("ui").map(|ui| json!({ "mode": ui["mode"], "tool": ui["tool"], "planFloor": ui["planFloor"], "look": ui["look"] })),
        "note": "map-frame meters; the screenshot's grid lines are 1 m apart, labelled at their x/y values",
    });
    if bool_arg(&args, "screenshot", true) {
        let image = app.capture(json!({ "overlay": true, "topDown": bool_arg(&args, "topDown", false) })).await?;
        let data = image.split_once(',').map_or(image.as_str(), |(_, data)| data).to_string();
        result["images"] = json!([{ "mimeType": "image/png", "data": data }]);
    }
    Ok(Json(result))
}

async fn camera(State(app): State<Arc<App>>, Body(body): Body) -> Result<Json<Value>> {
    let target: [f32; 3] = serde_json::from_value(body["target"].clone()).context("target [x, y, z]")?;
    app.emit(json!({ "type": "setView", "target": target, "distance": body["distance"], "topDown": body["topDown"] }));
    Ok(Json(json!({ "ok": true })))
}

const UI_KEYS: [&str; 9] = ["mode", "tool", "planFloor", "paletteOpen", "floorOverlay", "showPaths", "look", "scope", "slice"];

async fn set_ui(State(app): State<Arc<App>>, Body(body): Body) -> Result<Json<Value>> {
    let patch = body.as_object().context("a JSON object of UI fields")?;
    if let Some(unknown) = patch.keys().find(|key| !UI_KEYS.contains(&key.as_str())) {
        return Err(ApiError(StatusCode::BAD_REQUEST, format!("unknown UI field {unknown} (one of {})", UI_KEYS.join(", "))));
    }
    if let Some(mode) = patch.get("mode") {
        if !matches!(mode.as_str(), Some("3d" | "split" | "2d")) {
            return Err(ApiError(StatusCode::BAD_REQUEST, "mode is 3d, split or 2d".into()));
        }
    }
    // kept with the session (a refresh restores it), then every page applies it
    if let Ok((id, workspace)) = session(&app, "") {
        let mut view = workspace.lock().unwrap().session.view.clone();
        if !view.is_object() {
            view = json!({});
        }
        if !view["ui"].is_object() {
            view["ui"] = json!({});
        }
        for (key, value) in patch {
            view["ui"][key] = value.clone();
        }
        app.set_view(&id, view)?;
    }
    app.emit(json!({ "type": "ui", "patch": patch }));
    Ok(Json(json!({ "ok": true, "applied": patch })))
}

async fn get_session(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (_, workspace) = session(&app, &id)?;
    let value = summary(&app, &workspace.lock().unwrap());
    Ok(Json(value))
}

async fn discard(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    app.discard(&id)?;
    Ok(Json(json!({ "ok": true })))
}

fn binary(bytes: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()
}

async fn points(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Response> {
    let (_, workspace) = session(&app, &id)?;
    let bytes = tokio::task::spawn_blocking(move || workspace.lock().unwrap().points_bytes()).await?;
    Ok(binary(bytes))
}

async fn paths(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    Ok(Json(session(&app, &id)?.1.lock().unwrap().paths()))
}

/// The raw-recording preview: 202 + a running job until it's ready, then f32 xyz points followed by the path.
async fn preview(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Response> {
    let (id, _) = session(&app, &id)?;
    let app2 = app.clone();
    let id2 = id.clone();
    let found = blocking(move || app2.preview(&id2)).await?;
    let Some(preview) = found else {
        return Ok((StatusCode::ACCEPTED, Json(json!({ "job": app.job(&id) }))).into_response());
    };
    let mut bytes = Vec::with_capacity(8 + (preview.points.len() + preview.path.len()) * 12);
    bytes.extend_from_slice(&(preview.points.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(preview.path.len() as u32).to_le_bytes());
    for p in preview.points.iter().chain(&preview.path) {
        for v in p {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    Ok(binary(bytes))
}

async fn build(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    // the defaults, with whatever was given on top
    let mut options = serde_json::to_value(mapping::build::BuildOptions::default())?;
    if let (Some(options), Some(given)) = (options.as_object_mut(), body.as_object()) {
        for (key, value) in given {
            if key != "id" {
                options.insert(key.clone(), value.clone());
            }
        }
    }
    let options: mapping::build::BuildOptions = serde_json::from_value(options).context("build options")?;
    Ok(Json(json!({ "job": app.build(&id, options)? })))
}

/// `defaults` with `given` merged in, objects key by key (so a partial `{"stitch": {"closureSpacing": 4}}` keeps the
/// rest of stitch).
fn merged<T: serde::Serialize + serde::de::DeserializeOwned>(defaults: T, given: &Value) -> anyhow::Result<T> {
    fn merge(into: &mut Value, from: &Value) {
        match (into, from) {
            (Value::Object(into), Value::Object(from)) => {
                for (key, value) in from {
                    if key == "id" {
                        continue;
                    }
                    match into.get_mut(key) {
                        Some(existing) if existing.is_object() && value.is_object() => merge(existing, value),
                        _ => {
                            into.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
            (into, from) => *into = from.clone(),
        }
    }
    let mut value = serde_json::to_value(defaults)?;
    if given.is_object() {
        merge(&mut value, given);
    }
    Ok(serde_json::from_value(value)?)
}

/// 202 + a job while what the steps need is read in the background: the recording being opened (an .mcap with no
/// index), or its tf when that's big (a "read" job, or the preview's first stage). Then the step list itself.
async fn generate_status(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Response> {
    let (id, workspace) = session(&app, &id)?;
    let accepted = |job: crate::app::Job| Ok((StatusCode::ACCEPTED, Json(json!({ "job": job }))).into_response());
    let running = app.job(&id).filter(|job| job.state == "running");
    if let Some(job) = running.clone().filter(|job| job.kind == "open") {
        return accepted(job);
    }
    let (path, map) = {
        let ws = workspace.lock().unwrap();
        (std::path::PathBuf::from(ws.session.recording_path.clone()), ws.session.map().to_string())
    };
    let path2 = path.clone();
    let slow = blocking(move || Ok(dimos_recording::Recording::open(&path2)?.tf_bytes_to_read()? >= crate::app::SLOW_TF_BYTES)).await?;
    if slow {
        match running {
            None => {
                if let Ok(job) = app.read_steps(&id, path.clone()) {
                    return accepted(job);
                }
            }
            Some(job) if job.kind == "read" || job.kind == "preview" => return accepted(job),
            // another job (a step the page started): read it here
            Some(_) => {}
        }
    }
    let data = app.store.dir.clone();
    Ok(Json(blocking(move || crate::pipeline::status(&data, &path, &map)).await?).into_response())
}

/// `estimateOdometry: true`: dimSLAM's odometry first, when the recording still needs it
fn estimate_odometry(body: &Value) -> bool {
    body["estimateOdometry"].as_bool().unwrap_or(false)
}

async fn generate_odometry(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    Ok(Json(json!({ "job": app.generate_odometry(&id)? })))
}

async fn generate_tags(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let options = merged(mapping::tags::TagOptions::default(), &body).context("tag options")?;
    Ok(Json(json!({ "job": app.generate_tags(&id, options, estimate_odometry(&body))? })))
}

async fn generate_tf(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, workspace) = session(&app, &id)?;
    let (path, map) = {
        let ws = workspace.lock().unwrap();
        (std::path::PathBuf::from(ws.session.recording_path.clone()), ws.session.map().to_string())
    };
    let defaults = blocking(move || Ok(crate::pipeline::default_correction(&path, &map))).await?;
    let options = merged(defaults, &body).context("tf correction options")?;
    // the tags step's options, for when it has to run first
    let tag_options = match body.get("tags").filter(|v| v.is_object()) {
        Some(given) => Some(merged(mapping::tags::TagOptions::default(), given).context("tag options")?),
        None => None,
    };
    Ok(Json(json!({ "job": app.generate_tf(&id, options, tag_options, estimate_odometry(&body))? })))
}

async fn generate_global(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let options = merged(mapping::global::GlobalOptions::default(), &body).context("global map options")?;
    Ok(Json(json!({ "job": app.generate_global(&id, options, estimate_odometry(&body))? })))
}

async fn generate_colors(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let options = merged(mapping::colors::ColorOptions::default(), &body).context("camera color options")?;
    let global = merged(mapping::global::GlobalOptions::default(), &body["global"]).context("global map options")?;
    Ok(Json(json!({ "job": app.generate_colors(&id, options, global)? })))
}

async fn colors(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Response> {
    let (_, workspace) = session(&app, &id)?;
    let bytes = tokio::task::spawn_blocking(move || workspace.lock().unwrap().colors_bytes()).await?;
    Ok(binary(bytes))
}

async fn generate_premap(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, workspace) = session(&app, &id)?;
    let options = merged(mapping::premap::PremapOptions::default(), &body).context("premap options")?;
    // the tf step's options, for when it has to run first
    let tf_options = match body.get("tf").filter(|v| v.is_object()).cloned() {
        Some(given) => {
            let (path, map) = {
                let ws = workspace.lock().unwrap();
                (std::path::PathBuf::from(ws.session.recording_path.clone()), ws.session.map().to_string())
            };
            let defaults = blocking(move || Ok(crate::pipeline::default_correction(&path, &map))).await?;
            Some(merged(defaults, &given).context("tf correction options")?)
        }
        None => None,
    };
    Ok(Json(json!({ "job": app.generate_premap(&id, options, tf_options)? })))
}

async fn generate_recorded(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let stream = body["stream"].as_str().map(String::from);
    let voxel = body["voxelSize"].as_f64().map(|v| v as f32);
    Ok(Json(json!({ "job": app.use_recorded_map(&id, stream, voxel)? })))
}

async fn cancel(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    Ok(Json(json!({ "cancelled": app.cancel(&id) })))
}

async fn op(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, workspace) = session(&app, &id)?;
    let name = body["op"].as_str().context("op is required")?.to_string();
    const OPS: [&str; 8] = ["floating", "outliers", "floor", "walls", "keepWalls", "cropOutside", "deleteInside", "cropHeight"];
    if !OPS.contains(&name.as_str()) {
        return Err(ApiError(StatusCode::BAD_REQUEST, format!("op must be one of {}", OPS.join(", "))));
    }
    let region = parse_region(&workspace.lock().unwrap(), &body["region"])?;
    if matches!(name.as_str(), "cropOutside" | "deleteInside") && !matches!(region, Region::Box { .. }) {
        return Err(ApiError(StatusCode::BAD_REQUEST, format!("{name} needs a box region")));
    }
    let params = if body["params"].is_object() { body["params"].clone() } else { json!({}) };
    let result = if body["preview"].as_bool().unwrap_or(false) {
        blocking(move || workspace.lock().unwrap().op(&name, &params, &region, true)).await?
    } else {
        edit(&app, id, move |w| w.op(&name, &params, &region, false)).await?
    };
    Ok(Json(serde_json::to_value(result)?))
}

async fn transform(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    match body["kind"].as_str() {
        Some("rotate") => {
            let degrees = body["degrees"].as_f64().context("degrees is required for rotate")?;
            edit(&app, id, move |w| w.rotate_yaw(degrees)).await?;
        }
        Some("level") => {
            edit(&app, id, |w| w.level().map(|_| ())).await?;
        }
        Some("set") => {
            let transform: crate::session::Transform = serde_json::from_value(body["transform"].clone()).context("transform {translation, rotation}")?;
            edit(&app, id, move |w| w.set_transform("Set the map transform", transform)).await?;
        }
        _ => return Err(ApiError(StatusCode::BAD_REQUEST, "kind is rotate, level or set".into())),
    }
    Ok(Json(json!({ "ok": true })))
}

/// The local floor: per storey, a grid of floor heights (null where unknown) and which were measured.
async fn floor(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (_, workspace) = session(&app, &id)?;
    let (model, version) = blocking(move || {
        let mut workspace = workspace.lock().unwrap();
        workspace.floor_model().map(|m| (m, workspace.map_version))
    })
    .await?;
    let storeys: Vec<Value> = model
        .storeys
        .iter()
        .map(|s| {
            json!({
                "level": s.level,
                "band": s.band,
                "heights": s.heights.iter().map(|h| if h.is_nan() { None } else { Some((h * 1000.0).round() / 1000.0) }).collect::<Vec<_>>(),
                "measured": s.measured.iter().map(|m| *m as u8).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(Json(json!({ "mapVersion": version, "cell": model.cell, "origin": model.origin, "width": model.width, "height": model.height, "storeys": storeys })))
}

async fn set_slice(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let slice: Option<crate::session::Slice> = match &body {
        Value::Null => None,
        Value::Object(fields) if fields.is_empty() => None,
        other => Some(serde_json::from_value(other.clone()).context("slice {zMin, zMax, yaw, xMin, xMax, yMin, yMax}")?),
    };
    edit(&app, id, move |w| w.set_slice(slice)).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn set_map_name(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let name = body["name"].as_str().context("name is required")?.to_string();
    let name = edit(&app, id, move |w| w.set_map_name(&name)).await?;
    Ok(Json(json!({ "mapName": name })))
}

async fn alignment(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (_, workspace) = session(&app, &id)?;
    let yaw = blocking(move || Ok(workspace.lock().unwrap().alignment_yaw())).await?;
    Ok(Json(json!({ "yaw": yaw })))
}

async fn modify(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let mut body = body;
    let tool = body["tool"].as_str().unwrap_or_default().to_string();
    let mut default = |key: &str, value: Value| {
        if body.get(key).is_none_or(Value::is_null) {
            body[key] = value;
        }
    };
    default("relative", json!(true));
    default("fullColumn", json!(false));
    default("zEnd", json!(if tool == "erase" { 1.8 } else { 2.5 }));
    default("width", json!(if tool == "draw" { 0.1 } else { 0.4 }));
    default("height", json!(1.0));
    if tool == "fill_floor" || tool == "fillFloor" {
        default("radius", json!(0.5));
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("id");
    }
    let request: Modify = serde_json::from_value(body).context("tool is erase {floor, path, radius}, draw {floor, path}, straighten {floor, from, to} or fill_floor {floor, path, radius}")?;
    let result = edit(&app, id, move |w| w.modify(&request)).await?;
    Ok(Json(serde_json::to_value(result)?))
}

async fn list_annotations(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (_, workspace) = session(&app, &id)?;
    let annotations = serde_json::to_value(&workspace.lock().unwrap().session.annotations)?;
    Ok(Json(annotations))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum NewAnnotation {
    #[serde(rename_all = "camelCase")]
    Box {
        label: String,
        #[serde(rename = "box")]
        region: crate::session::Box3Json,
        #[serde(default)]
        source: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Plane {
        label: String,
        center: [f32; 3],
        normal: [f32; 3],
        size: [f32; 2],
        #[serde(default)]
        source: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Point {
        label: String,
        position: [f32; 3],
        #[serde(default)]
        source: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    PlanPoint { floor: usize, name: String, position: [f32; 2] },
    #[serde(rename_all = "camelCase")]
    NamedLocation {
        name: String,
        /// [x, y, z], or [x, y] with `floor`
        position: Vec<f32>,
        #[serde(default)]
        floor: Option<usize>,
        /// what the page's view draws there: {surfaces: [zMin, zMax], floor?: [zMin, zMax]} (map frame)
        #[serde(default)]
        shown: Option<crate::workspace::Shown>,
        /// the heading to face on arrival, radians about +z (none: any)
        #[serde(default)]
        yaw: Option<f32>,
    },
    #[serde(rename_all = "camelCase")]
    Area {
        floor: usize,
        name: String,
        #[serde(default = "crate::session::no_go")]
        kind: String,
        polygon: Vec<[f32; 2]>,
        #[serde(default = "one_meter")]
        height: f32,
    },
    #[serde(rename_all = "camelCase")]
    Prism {
        floor: usize,
        label: String,
        #[serde(default = "crate::session::no_go")]
        kind: String,
        polygon: Vec<[f32; 2]>,
        #[serde(default = "one_meter")]
        height: f32,
        #[serde(default)]
        base: Option<f32>,
        #[serde(default)]
        source: Option<String>,
    },
    View(crate::session::SavedView),
}

fn one_meter() -> f32 {
    1.0
}

pub fn add(workspace: &mut Workspace, annotation: NewAnnotation) -> anyhow::Result<String> {
    let source = |source: Option<String>| source.unwrap_or_else(|| "user".into());
    match annotation {
        NewAnnotation::Box { label, region, source: by } => workspace.add_box(&label, parse_box(&serde_json::to_value(region)?)?, &source(by)),
        NewAnnotation::Plane { label, center, normal, size, source: by } => workspace.add_plane(&label, center, normal, size, &source(by)),
        NewAnnotation::Point { label, position, source: by } => workspace.add_point(&label, position, &source(by)),
        NewAnnotation::PlanPoint { floor, name, position } => workspace.add_named_location(&name, &position, Some(floor), Default::default(), None),
        NewAnnotation::NamedLocation { name, position, floor, shown, yaw } => workspace.add_named_location(&name, &position, floor, shown.unwrap_or_default(), yaw),
        NewAnnotation::Area { floor, name, kind, polygon, height } => workspace.add_prism(floor, &name, &kind, polygon, height, None, "user"),
        NewAnnotation::Prism { floor, label, kind, polygon, height, base, source: by } => workspace.add_prism(floor, &label, &kind, polygon, height, base, &source(by)),
        NewAnnotation::View(view) => workspace.add_view(view),
    }
}

async fn add_annotation(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let mut body = body;
    // the agent's shorthand: a namedLocation/planPoint/area/view named by `label`, a box/point/plane/prism labelled by `name`; a view defaults to a floor plan's band
    if body["type"] == "view" {
        for (key, value) in [("floor", json!(0)), ("follow", json!(true)), ("zMin", json!(0.1)), ("zMax", json!(1.8))] {
            if body.get(key).is_none_or(Value::is_null) {
                body[key] = value;
            }
        }
    }
    let (named, labelled) = (body.get("name").cloned(), body.get("label").cloned());
    if matches!(body["type"].as_str(), Some("namedLocation" | "planPoint" | "area" | "view")) && named.is_none() {
        body["name"] = labelled.unwrap_or(json!(""));
    } else if labelled.is_none() {
        body["label"] = named.unwrap_or(json!(""));
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("id");
    }
    let annotation: NewAnnotation = serde_json::from_value(body).context("annotation (see type)")?;
    let created = edit(&app, id, move |w| add(w, annotation)).await?;
    Ok(Json(json!({ "id": created })))
}

async fn patch_annotation(State(app): State<Arc<App>>, Path((id, annotation)): Path<(String, String)>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let mut patch = body;
    if let Some(object) = patch.as_object_mut() {
        object.remove("id");
        object.remove("annotation");
    }
    edit(&app, id, move |w| w.update_annotation(&annotation, Some(&patch))).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn delete_annotation(State(app): State<Arc<App>>, Path((id, annotation)): Path<(String, String)>) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    edit(&app, id, move |w| w.update_annotation(&annotation, None)).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn fit_box(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, workspace) = session(&app, &id)?;
    let region: Box3 = parse_box(&body["box"])?;
    let (fit, used) = blocking(move || workspace.lock().unwrap().fit_box(&region)).await?;
    let mut result = json!({ "box": crate::session::Box3Json::from(fit), "voxels": used });
    if body["add"].as_bool().unwrap_or(false) {
        let label = body["label"].as_str().unwrap_or("object").to_string();
        let source = body["source"].as_str().unwrap_or("agent").to_string();
        result["id"] = json!(edit(&app, id, move |w| w.add_box(&label, fit, &source)).await?);
    }
    Ok(Json(result))
}

async fn query(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (_, workspace) = session(&app, &id)?;
    let limit = body["limit"].as_u64().unwrap_or(40) as usize;
    Ok(Json(
        blocking(move || {
            let workspace = workspace.lock().unwrap();
            let region = parse_region(&workspace, &body["region"])?;
            Ok(workspace.query(&region, limit))
        })
        .await?,
    ))
}

async fn find(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (_, workspace) = session(&app, &id)?;
    Ok(Json(
        blocking(move || {
            let workspace = workspace.lock().unwrap();
            let region = parse_region(&workspace, &body["region"])?;
            Ok(json!({ "objects": find_objects(&workspace, &region, body["minVoxels"].as_u64().unwrap_or(25) as usize, body["maxHeight"].as_f64().unwrap_or(2.0) as f32) }))
        })
        .await?,
    ))
}

async fn plans(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let multi_floor = body["multiFloor"].as_bool().unwrap_or(true);
    let levels: Option<Vec<f32>> = serde_json::from_value(body["levels"].clone()).ok();
    let options: mapping::floorplan::PlanOptions = serde_json::from_value(body["options"].clone()).unwrap_or_default();
    let floors = edit(&app, id, move |w| w.generate_plans(multi_floor, levels, options)).await?;
    Ok(Json(json!({ "floors": floors })))
}

/// `{floor}`: the plan as JSON with its image; `{floor}.png`: the bare image (what the page shows).
async fn plan(State(app): State<Arc<App>>, Path((id, floor)): Path<(String, String)>) -> Result<Response> {
    let (_, workspace) = session(&app, &id)?;
    let png_only = floor.ends_with(".png");
    let index: usize = floor.trim_end_matches(".png").parse().context("floor is a storey index")?;
    let workspace = workspace.lock().unwrap();
    let plan = workspace.session.plans.get(index).context("no such floor plan (POST .../plans first)")?;
    if png_only {
        return Ok(([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")], plan.png()).into_response());
    }
    let annotations = &workspace.session.annotations;
    use base64::Engine;
    let image = base64::engine::general_purpose::STANDARD.encode(plan.png());
    Ok(Json(json!({
        "floor": index,
        "z": plan.z,
        "resolution": plan.resolution,
        "origin": plan.origin,
        "width": plan.width,
        "height": plan.height,
        "pixelToMeters": "x = origin[0] + (column + 0.5) * resolution; y = origin[1] + (height - 1 - row + 0.5) * resolution (row 0 is the image's top)",
        "points": annotations.named_locations.iter().filter(|l| workspace.storey_at(l.position[2]) == index).collect::<Vec<_>>(),
        "zones": annotations.prisms.iter().filter(|p| p.floor == index).collect::<Vec<_>>(),
        "images": [{ "mimeType": "image/png", "data": image }],
    }))
    .into_response())
}

async fn undo(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let label = edit(&app, id, |w| Ok(w.undo())).await?;
    Ok(Json(json!({ "undone": label })))
}

async fn redo(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    let label = edit(&app, id, |w| Ok(w.redo())).await?;
    Ok(Json(json!({ "redone": label })))
}

async fn report_view(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    app.set_view(&id, body)?;
    Ok(Json(json!({ "ok": true })))
}

async fn save(State(app): State<Arc<App>>, Path(id): Path<String>) -> Result<Json<Value>> {
    let (id, _) = session(&app, &id)?;
    Ok(Json(json!({ "job": app.save(&id)? })))
}

/// Queues the recording in Desktop's upload queue; with unsaved edits and saveFirst, after a save job finishes.
async fn upload(State(app): State<Arc<App>>, Path(id): Path<String>, Body(body): Body) -> Result<Json<Value>> {
    let (id, workspace) = session(&app, &id)?;
    let (unsaved, built) = {
        let workspace = workspace.lock().unwrap();
        (workspace.session.revision != workspace.session.saved_revision, workspace.map.is_some())
    };
    let desktop = app.desktop_url.get().cloned().unwrap_or_default();
    if desktop.is_empty() {
        bail_api(StatusCode::SERVICE_UNAVAILABLE, "uploads go through dimOS Desktop's queue, and this server wasn't started by Desktop (no desktopUrl in DIMOS_APP)")?;
    }
    if body["saveFirst"].as_bool().unwrap_or(true) && unsaved && built {
        let job = app.save(&id)?;
        let app = app.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                match app.job(&id) {
                    Some(current) if current.id == job.id && current.state == "running" => continue,
                    Some(current) if current.id == job.id && current.state != "done" => {
                        app.emit(json!({ "type": "upload", "error": format!("not uploaded: the save {}{}", current.state, current.error.map(|e| format!(": {e}")).unwrap_or_default()) }));
                        return;
                    }
                    _ => break,
                }
            }
            let Ok((_, workspace)) = session(&app, &id) else { return };
            let path = workspace.lock().unwrap().session.recording_path.clone();
            match crate::desktop::post(&desktop, "/gateways/dimos/cloud/uploads", &json!({ "path": path })).await {
                Ok(upload) => app.emit(json!({ "type": "upload", "upload": upload })),
                Err(error) => app.emit(json!({ "type": "upload", "error": format!("{error:#}") })),
            }
        });
        return Ok(Json(json!({ "job": job, "note": "saving into the recording first; it is queued for upload when the save finishes" })));
    }
    let path = workspace.lock().unwrap().session.recording_path.clone();
    let upload = crate::desktop::post(&desktop, "/gateways/dimos/cloud/uploads", &json!({ "path": path })).await?;
    app.emit(json!({ "type": "upload", "upload": upload }));
    Ok(Json(json!({ "upload": upload })))
}

fn bail_api(status: StatusCode, message: &str) -> Result<()> {
    Err(ApiError(status, message.into()))
}

async fn capture(State(app): State<Arc<App>>, Path(request): Path<u64>, body: Bytes) -> Result<Json<Value>> {
    let image = String::from_utf8(body.to_vec()).context("capture must be a data URL")?;
    if !image.starts_with("data:") {
        return Err(ApiError(StatusCode::BAD_REQUEST, "capture must be a data URL".into()));
    }
    Ok(Json(json!({ "delivered": app.deliver_capture(request, image) })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body as HttpBody;
    use tower::ServiceExt;

    fn app() -> (Arc<App>, axum::Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(dir.path().join("data"), dir.path().to_path_buf());
        let router = routes().router.with_state(app.clone());
        (app, router, dir)
    }

    async fn call(router: &axum::Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = axum::http::Request::builder().method(method).uri(path);
        let request = match body {
            Some(body) => request.header("content-type", "application/json").body(HttpBody::from(body.to_string())),
            None => request.body(HttpBody::empty()),
        };
        let response = router.clone().oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn recording(dir: &std::path::Path) -> String {
        let path = dir.join("r.db");
        let mut db = dimos_recording::db::Connection::open(&path).unwrap();
        dimos_recording::db::write_stream(&mut db, "lidar", "sensor_msgs.PointCloud2", &[]).unwrap();
        path.display().to_string()
    }

    /// every listed endpoint is routed: with no session open each answers with a readable JSON error or a result,
    /// never the router's bare 404 / 405
    #[test]
    fn partial_options_merge_over_the_defaults() {
        let options: mapping::global::GlobalOptions = merged(mapping::global::GlobalOptions::default(), &json!({ "tf": { "quality": "high" }, "rrd": { "enabled": true }, "build": { "voxelSize": 0.1 } })).unwrap();
        assert_eq!(options.tf.unwrap().quality, mapping::correct::Quality::High);
        assert!(options.rrd.enabled && options.rrd.map, "the rest of rrd kept");
        assert!((options.build.voxel_size - 0.1).abs() < 1e-6 && options.build.ray_tracing);
    }

    #[tokio::test]
    async fn every_endpoint_is_routed() {
        let (_app, router, _dir) = app();
        let table = routes();
        for endpoint in &table.endpoints {
            let path = endpoint["path"].as_str().unwrap().replace("{id}", "current").replace("{annotation}", "a").replace("{floor}", "0");
            let method = endpoint["method"].as_str().unwrap();
            let (status, body) = call(&router, method, &format!("/{path}"), None).await;
            assert!(status.is_success() || body["error"].is_string(), "{method} {path}: {status} {body}");
            assert!(endpoint["description"].as_str().unwrap().len() > 10);
        }
        let (status, body) = call(&router, "GET", "/openapi.json", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, openapi());
        assert!(table.endpoints.iter().any(|e| e["role"] == "view"));
        assert!(table.endpoints.iter().any(|e| e["role"] == "context"));
    }

    #[tokio::test]
    async fn open_annotate_undo_and_errors() {
        let (app, router, dir) = app();
        let path = recording(dir.path());
        let (status, _) = call(&router, "GET", "/api/status", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "nothing open yet");
        let (status, body) = call(&router, "POST", "/api/open", Some(json!({ "path": "nope.db" }))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let mut events = app.events.subscribe();
        let (status, opened) = call(&router, "POST", "/api/open", Some(json!({ "path": "r.db" }))).await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        assert_eq!(opened["recordingPath"], path);
        assert_eq!(events.try_recv().unwrap()["type"], "opened");
        let (_, status_body) = call(&router, "GET", "/api/status", None).await;
        assert_eq!(status_body["stage"], "raw");
        // the agent's shorthand and the page's form both add
        let (status, added) = call(&router, "POST", "/api/sessions/current/annotations", Some(json!({ "type": "point", "label": "dock", "position": [1, 2, 0] }))).await;
        assert_eq!(status, StatusCode::OK, "{added}");
        let id = added["id"].as_str().unwrap().to_string();
        let (status, _) = call(&router, "POST", "/api/sessions/current/annotations", Some(json!({ "type": "box", "label": "x", "box": { "center": [0, 0, 0], "size": [0, 1, 1] } }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (_, listed) = call(&router, "GET", "/api/sessions/current/annotations", None).await;
        assert_eq!(listed["points"][0]["label"], "dock");
        let (status, _) = call(&router, "PATCH", &format!("/api/sessions/current/annotations/{id}"), Some(json!({ "label": "door" }))).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(&router, "PATCH", "/api/sessions/current/annotations/nope", Some(json!({ "label": "x" }))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, undone) = call(&router, "POST", "/api/sessions/current/undo", None).await;
        assert!(undone["undone"].is_string());
        let (_, listed) = call(&router, "GET", &format!("/api/sessions/{}/annotations", opened["id"].as_str().unwrap()), None).await;
        assert_eq!(listed["points"][0]["label"], "dock");
        let (_, redone) = call(&router, "POST", "/api/sessions/current/redo", None).await;
        assert!(redone["redone"].is_string());
        let (status, _) = call(&router, "DELETE", &format!("/api/sessions/current/annotations/{id}"), None).await;
        assert_eq!(status, StatusCode::OK);
        // map edits need a built map; build options are validated
        let (status, body) = call(&router, "POST", "/api/sessions/current/op", Some(json!({ "op": "floating" }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, _) = call(&router, "POST", "/api/sessions/current/op", Some(json!({ "op": "explode" }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(&router, "POST", "/api/sessions/current/save", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "nothing built to save");
        let (status, _) = call(&router, "POST", "/api/sessions/current/transform", Some(json!({ "kind": "spin" }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(&router, "POST", "/api/sessions/current/upload", None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "not started by Desktop");
    }

    #[tokio::test]
    async fn a_fresh_start_asks_for_a_recording_and_offers_the_last() {
        let (_, router, dir) = app();
        recording(dir.path());
        call(&router, "POST", "/api/open", Some(json!({ "path": "r.db" }))).await;
        let (_, state) = call(&router, "GET", "/api/state", None).await;
        assert!(state["session"].is_object() && state["last"].is_null(), "{state}");
        // the server restarts (Desktop opened again): nothing is loaded, the last recording is offered
        let restarted = App::new(dir.path().join("data"), dir.path().to_path_buf());
        let router = routes().router.with_state(restarted);
        let (_, state) = call(&router, "GET", "/api/state", None).await;
        assert!(state["active"].is_null() && state["session"].is_null(), "{state}");
        assert_eq!(state["last"]["path"], dir.path().join("r.db").display().to_string());
    }

    #[tokio::test]
    async fn browse_lists_folders_and_recordings_anywhere_and_opens_one() {
        use std::os::unix::fs::PermissionsExt;
        let (_, router, dir) = app();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("sub")).unwrap();
        let path = recording(&elsewhere);
        std::fs::write(elsewhere.join("notes.txt"), "").unwrap();
        std::fs::write(elsewhere.join(".hidden.db"), "").unwrap();
        let query = |p: &std::path::Path| format!("/api/browse?dir={}", p.display().to_string().replace(' ', "%20"));
        let (status, listed) = call(&router, "GET", &query(&elsewhere), None).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let names: Vec<_> = listed["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["sub", "r.db"], "folders first, recordings only, no dotfiles");
        assert_eq!(listed["parent"], std::fs::canonicalize(dir.path()).unwrap().display().to_string());
        let file = &listed["entries"][1];
        assert!(file["writable"].as_bool().unwrap() && !file["isDir"].as_bool().unwrap() && file["size"].as_u64().unwrap() > 0);
        // a recording's own path lists its folder, with it selected; a read-only folder's recording says so
        let (_, listed) = call(&router, "GET", &query(std::path::Path::new(&path)), None).await;
        assert_eq!(listed["selected"], "r.db");
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o555)).unwrap();
        let (_, locked) = call(&router, "GET", &query(&elsewhere), None).await;
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(locked["entries"][1]["writable"], false, "{locked}");
        assert_eq!(call(&router, "GET", &query(&elsewhere.join("nope")), None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&router, "GET", "/api/browse?dir=relative", None).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&router, "GET", &query(&elsewhere.join("notes.txt")), None).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&router, "GET", "/api/browse", None).await.0, StatusCode::OK, "$HOME");
        // outside the recordings folder: opened by its path, which is its id
        let (status, opened) = call(&router, "POST", "/api/open", Some(json!({ "path": path, "id": path, "name": "r.db", "writable": true }))).await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        assert_eq!(opened["recordingPath"], path);
        assert_eq!(opened["writable"], true);
        // a file we can't write (made by root) is read-only even in a writable folder, and says how to fix it
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let (_, reopened) = call(&router, "POST", "/api/open", Some(json!({ "path": path, "id": path, "name": "r.db", "writable": true }))).await;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(reopened["writable"], false, "{reopened}");
        assert!(reopened["writeFix"].as_str().unwrap().contains(&format!("chmod u+w '{}'", path)), "{reopened}");
        // after the chmod the session says writable without reopening
        let (_, now) = call(&router, "GET", &format!("/api/sessions/{}", reopened["id"].as_str().unwrap()), None).await;
        assert_eq!(now["writable"], true, "{now}");
        assert!(now["writeFix"].is_null());
    }

    #[tokio::test]
    async fn ui_and_camera_reach_the_page() {
        let (app, router, dir) = app();
        recording(dir.path());
        call(&router, "POST", "/api/open", Some(json!({ "path": "r.db" }))).await;
        let mut events = app.events.subscribe();
        let (status, _) = call(&router, "PATCH", "/api/ui", Some(json!({ "mode": "2d", "planFloor": 1 }))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(events.try_recv().unwrap(), json!({ "type": "ui", "patch": { "mode": "2d", "planFloor": 1 } }));
        let (_, state) = call(&router, "GET", "/api/state", None).await;
        assert_eq!(state["session"]["view"]["ui"]["mode"], "2d", "kept with the session");
        assert_eq!(call(&router, "PATCH", "/api/ui", Some(json!({ "mode": "4d" }))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&router, "PATCH", "/api/ui", Some(json!({ "colour": "red" }))).await.0, StatusCode::BAD_REQUEST);
        let (status, _) = call(&router, "POST", "/api/camera", Some(json!({ "target": [1, 2, 0], "topDown": true }))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(events.try_recv().unwrap()["type"], "setView");
        assert_eq!(call(&router, "POST", "/api/camera", Some(json!({}))).await.0, StatusCode::BAD_REQUEST);
        // no page to take the screenshot
        let (status, body) = call(&router, "GET", "/api/view?screenshot=false", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.get("images").is_none());
    }
}
