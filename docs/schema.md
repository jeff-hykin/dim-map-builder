# What "Save into recording" writes

The Map Editor writes its result into the recording it opened, as new streams (`.db`) or channels (`.mcap`) beside the
recording's own data, which is never modified.

A recording can hold several maps of the same space, so each one is saved under a **map name** — `v1` by default, or
the first `v<n>` the recording hasn't got a map under; the Save panel's box takes any plain identifier (a letter, then
letters, digits and underscores; a name that isn't one is refused, never quietly changed into one). Every stream of a
map goes under its name:

- an `.mcap` channel can hold slashes, so there it is **`map/<name>/<leaf>`**
- a `.db` stream becomes a SQLite table name, so there it is **`map_<name>_<leaf>`**

That is the same name spelled two ways: dimos reads an `.mcap` topic with its slashes folded to underscores, so a
reader sees one stream either way. Below, `<map>` stands for whichever of the two the file is.

Everything is in the map's own frame, **`map/<name>`** (so two maps of one space never share a frame); `transform` (in
the annotations JSON) maps the recording's own world frame into it, so `map/<name> ← world` is recoverable for anything
else in the recording. Saving again replaces that map's streams (a smaller number of floors also removes the stale
`floor_<n>`, and the `map_builder_*` / `/map_builder/*` streams earlier versions wrote are dropped); the flat `map/...`
streams of versions before map names are left exactly as they were, so a recording saved then still opens in both.

| Stream / channel (`.db`: memory2, codec `lcm`; `.mcap`: encoding `lcm`, metadata `lcm_type`) | dimos type | Content |
| --- | --- | --- |
| `<map>/cloud` | `sensor_msgs.PointCloud2` | The edited map as one cloud, `frame_id: "map/<name>"`: what dimos's relocalization loads as its premap. Generate writes it first (in the recording's world frame); Save replaces it with the edited map |
| `<map>/voxels` | `sensor_msgs.PointCloud2` | The edited voxel map (cleanup, erase, draw, straightened walls applied): one point per voxel (center), `x`,`y`,`z` float32, plus `rgb` (PCL's packed float32, bits `0x00RRGGBB`; a voxel no camera saw is gray 128) when the map has camera colors, `frame_id: "map/<name>"` |
| `<map>/path` | `nav_msgs.Path` | The loop-closed sensor path, `frame_id: "map/<name>"` |
| `<map>/annotations` | `std_msgs.String` | JSON, below |
| `<map>/views` | `std_msgs.String` | JSON: the saved 2D views (the "2D maps"), the same list as `annotations.views` |
| `<map>/slice` | `std_msgs.String` | JSON: the slicer's view `{ zMin, zMax, yaw, xMin, xMax, yMin, yMax }` or `null`, the same as `annotations.slice` |
| `<map>/floor_<n>` | `nav_msgs.OccupancyGrid` | Only when exported (Saved views → Export occupancy grids): storey `n`'s grid, `-1` unknown, `0` free floor, `100` occupied. `info.origin.position` = the grid's (0,0) corner, with `z` = the floor's height |
| `<map>/named_locations` | `visualization_msgs.InteractiveMarkerUpdate` | The whole list of places by name, in the map's coordinates: what dimos's relocalization seeds a premap's locations from, and where the editor reads an existing map's places back from. The recording's own `/named_locations` (as the robot recorded it) only ever seeds a map that has no save of its own, so a recording can drop that stream without a saved map losing its places |

Every edit kind lands in these: the voxel edits (cleanup, erase, draw, straightened walls) in `<map>/voxels`; the map
transform, boxes, planes, points, zones, floors, named points, saved views and the slice in
`<map>/annotations` (views and slice also in their own streams). The local floor model isn't saved: it's recomputed
from `<map>/voxels`. Only the undo history stays in the working session.

Each stream holds one message, stamped with the save time. Read them with dimos (`SqliteStore(path).stream(name)`), the
`mcap` Python package, Foxglove (the `.mcap`), or this repo's `crates/dimos-recording`.

## `<map>/annotations` (JSON, `schema: "dimos.map_builder.v1"`)

```ts
{
    schema: "dimos.map_builder.v1"
    savedAt: number                 // unix seconds
    frame: "map"
    worldFrame: string              // the recording's frame the map was built in (e.g. "odom", "world")
    transform: { translation: [x, y, z], rotation: [x, y, z, w] }   // map ← worldFrame
    voxelSize: number               // meters
    annotations: {
        boxes:  { id, label, box: { center: [x, y, z], size: [dx, dy, dz], yaw /* rad about +z */ }, source: "user" | "agent" }[]
        planes: { id, label, center: [x, y, z], normal: [x, y, z], size: [w, h], source }[]
        points: { id, label, position: [x, y, z], source }[]
        floors: { index, name, z }[]                       // z = the floor's height in "map"
        planPoints: { id, floor, name, position: [x, y] }[]    // named spots on a floor plan
        prisms: { id, label, floor, kind, polygon: [[x, y], ...], base, height, source }[]  // a zone: z from base to base + height over the polygon; kind "no-go" (navigation stays out) or "keep-in" (navigation stays inside)
        views: { id, name, floor, follow, zMin, zMax, center: [x, y] | null, pixelsPerMeter | null }[]
            // a 2D map: storey `floor` sliced from zMin to zMax (over the local floor when follow, else absolute z)
        slice: { zMin, zMax, yaw, xMin, xMax, yMin, yMax } | null
            // the slicer's view, not an edit (<map>/voxels holds every voxel): show z in zMin..zMax, turn the map by yaw
            // (radians about +z through the origin), then x in xMin..xMax and y in yMin..yMax in that turned frame
    }
    floorStreams: string[]          // floor index → the stream / topic holding its OccupancyGrid
    build: { voxelSize, worldFrame, cloudStream, scansUsed, scansSkipped, loops, notes, seconds } | null
}
```

All coordinates are meters in `map`. A zone is drawn from the top: its `base` is the lowest floor inside its polygon
and its top (`base + height`) the height asked for over the highest, so a ramp or a step under it is inside it whole
(moving its corners refits it). A navigation blueprint wanting the zones reads the annotations JSON and takes `prisms`
by `kind` for the floor it's on: a point is in a zone when (x, y) is inside the polygon and base ≤ z ≤ base + height;
`no-go` zones are rasterized into its costmap as obstacles, `keep-in` ones bound where it may go (the `OccupancyGrid` of
that floor shares the frame). Sessions and saves before zones held 2D `areas` ({ id, floor, name, kind, polygon }):
they are read in as zones of the same kind spanning the floor inside them plus 2 m, and never written again.

## Re-opening

Opening a recording asks which of its maps to open when it holds more than one (`GET api/maps` lists them); with one
there is nothing to pick, and with none the first save starts a new map under `default`. Opening a map reads its
`annotations` (or, from versions before map names, the flat `map/annotations`, or `map_builder_annotations` from earlier
still) and its own `named_locations`, and no working
session for it restores the map, the transform, every annotation, the saved views and the grids from these streams.

# What Generate writes

Generate's steps (the Generate dialog, or `POST api/sessions/{id}/generate/...`) also write into the recording in
place: a `.db` has the stream replaced, an `.mcap` has the topic replaced on its one channel (channel metadata
`map_builder_generation` = unix seconds): the step's new messages are appended and the previous run's chunks are cut
off the end of the file, or, inside it, covered by a filler record (opcode `0x80`, which every mcap reader skips) and
dropped from the index, so every reader (dimos, Foxglove, the Recordings app) sees one copy. The Map Editor never adds
a second channel to a topic: a recorded topic of the same name is refused, never replaced. A file written by an older
version (several channels on one topic, an edge on a second channel of `/tf`) still reads right (the newest wins) and
is brought to one channel per topic by the next step written into it. Nothing is left beside the recording but the two files asked for: the `.pc2.lcm` and,
when asked for, the `.rrd`. The high-quality tf correction runs icp_stitch on an `.mcap` itself (`stitch.inPlace`,
default on): the odometry is the recording's Odometry topic on the corrected edge's odometry, else that tf edge
(`tf_odometry`), and `raw_april_tags` are its tags. Its derived topics stay in the file next to the edge:
`/<odometry>_corrected` (the corrected Odometry), `/tf_corrected`, `/pose_graph`, `/tf_deformation_nodes_corrected`
(ROS 2 CDR, `written_by: icp_stitch`, replaced by the next run; when a recorded topic already has one of those names they
get a `_map_editor` suffix, and the recorded one is left alone). A `.db` (or a cloud registered in a root frame other
than the odometry's parent) runs on a temporary db in the app's data folder, deleted when the step ends.

| Stream / channel | dimos type | Content |
| --- | --- | --- |
| `/map/tf`, `/dimslam_odometry` | `tf2_msgs.TFMessage`, `nav_msgs.Odometry` | Step 0 (dimSLAM, for a lidar + IMU with no odometry): the lidar rig's pose at the end of every scan, as the edge `odom → <the root of the lidar's static tree>` (written like step 2's edge) and as Odometry (`odom` → that root; a `.db` stream `dimslam_odometry`), on the log clock. |
| `/dimslam_lidar` (`.mcap`) | `sensor_msgs.PointCloud2` | Step 0: every scan motion-compensated (each point moved to the scan's end along the poses interpolated between the previous scan's end and this one's, by the point's own time; a lidar with no point times is written as it is), low-confidence-tag, blind-range and every-3rd-point filtered as dimSLAM reads it, in the lidar's frame at the scan's end; channel metadata `derived_from` names the raw lidar, which the build and the tf correction's default then step aside for |
| `raw_april_tags` | `geometry_msgs.PoseStamped` | Step 1: every marker glimpse (AprilTag or ArUco, whichever dictionary step 1 ran with): the tag's pose in the camera's optical frame (`frame_id`), at the image's time. `.db` row tags (and pose columns = the same pose, as dimos's `add_april.py` writes): `marker_id`, `sharpness`, `reproj_px`, `tag_px`, `distance_m`, `view_angle_deg`, `lin_speed`, `ang_speed` (the camera's speed from tf; -1 unknown). `.mcap`: the same JSON object per message on `raw_april_tags/tags` (`std_msgs.String`) |
| `april_tags` | `geometry_msgs.PoseStamped` | Step 1: the glimpses that pass the quality gates, grouped per marker visit (a gap of more than 5 s starts a new one), each group reduced to one Huber-refined medoid pose; tags `marker_id`, `n_observations` |
| `tf` (`.db`) / `/map/tf` (`.mcap`) | `tf2_msgs.TFMessage` | Step 2: the drift correction as one edge, grandparent → parent (e.g. `world → odom`), at 10 Hz over the whole recording and at every keyframe, one transform per message (rows tagged `child_frame`). In a `.db` every transform of that edge already there is dropped from the tf streams (a message left empty is deleted), the way dtk's `db_tf_*` tools edit tf. In an `.mcap` every edge the Map Editor writes is on the one channel of `/map/tf` (encoded like the recording's tf, cdr or lcm), with metadata `map_builder_edge: "<parent>><child>,..."`; writing an edge rewrites that channel with the other edges carried over. Readers here take those edges from it instead of the recording's own tf. Foxglove reads it (it merges every tf topic); dimos's `StreamTF` and the Recordings app read only `tf`/`tf_static`, so they don't see it |
| `<map>/cloud` | `sensor_msgs.PointCloud2` | Step 3: the global map (through the corrected tf, ray traced, decimated, stray points removed), one message at the recording's start, in the world frame, with PCL's packed `rgb` field when camera colors ran (each point the color of its nearest colored voxel; none near: gray 128); Save writes the edited map there again (frame `map/<name>`). dimos relocalization finds a recording's maps by this stream and loads one as its premap, falling back to the flat `map_cloud` for a recording with no named map. Also written beside the recording as `<recording>_map_cloud.pc2.lcm` (that one LCM-encoded PointCloud2) |
| (camera colors) | | After loop closure: every Nth frame of the color camera, placed by tf through the corrected edge at its time, projected onto the map's voxels (CameraInfo's intrinsics and distortion) with a depth buffer per frame (each voxel splatted at its size on screen; a voxel more than 1.5 voxels behind the nearest surface on its pixel takes nothing from that frame), each voxel's color the average over the frames that saw it. Written into `<map>/cloud` (above) and, on Save, `<map>/voxels`; the run is recorded in `<map>/pipeline` (`colors`: options, camera stream and frame, frames used and skipped, voxels colored, the corrected tf's time) |
| `<map>/pipeline` | `std_msgs.String` | JSON: what each step last ran with, when, and what it found (so a later step knows whether it needs an earlier one, and the dialog shows it). Per map name, so two maps of one space each remember their own generation; the flat `map/pipeline` of versions before map names is still read when the map has none |

## GSC premap (step 4)

What GSC (dimos's `gsc_pgo`) needs to relocalize on this map and keep solving it (`POST .../generate/premap`). All
under the map's name, so `<map>` is `map/<name>` (`.mcap`) or `map_<name>` (`.db`); poses are in the corrected tf's
world frame (step 2's grandparent, e.g. `world` or `map`), not `map/<name>` (Save doesn't move these).

| Stream / channel | dimos type | Content |
| --- | --- | --- |
| `<map>/keyframes` | `sensor_msgs.PointCloud2` | One per keyframe GSC makes from one lidar + odometry pair (`cloudStream`, `odometryStream`), made by GSC's own keyframing (dimos-gsc-pgo `GscPgo::add_key_pose`, fed as pgo-eval feeds it: each scan with the newest odometry at or before it, both in GSC's body frame `bodyFrame`, default `base_link`; a keyframe once the odometry moved 0.5 m or turned 10°, re-sent points left out, scans gathered to 2000 points at 0.1 m voxels), at its odometry's time: the cloud in the body frame as GSC indexes it, x y z float32, `frame_id: "keyframe/<i>"` (i = its index, as dimos's go2 premap names keyframes). `.db` pose columns: its solved pose; tags `keyframe`, `frame` (the real frame), `world_frame` |
| `<map>/keyframe_poses` | `geometry_msgs.PoseStamped` | The same keyframes' solved poses (the corrected tf at its time: world ← the odometry's child frame), `frame_id` = the world frame, in keyframe order; tags `keyframe` |
| `<map>/keyframe_odometry` | `geometry_msgs.PoseStamped` | Each keyframe's odometry pose (GSC's body frame in the odometry's fixed frame, as the odometry reported it), at the keyframe's time. GSC aggregates a premap's place-recognition clouds with these, as its live side aggregates its own keyframes. `.db` pose columns: the same pose; tags `keyframe` |
| `<map>/odometry_edges` | `nav_msgs.Odometry` | The pose graph's odometry factors, keyframe i → i+1: `frame_id: "keyframe/<i>"`, `child_frame_id: "keyframe/<i+1>"`, pose = the relative pose between their two `keyframe_poses` (so the saved map is the graph's zero-cost point and only new evidence bends it), pose covariance (ROS order x y z rx ry rz, diagonal) = the tf step's `pgo` odometry variances; at the later keyframe's time; tags `from`, `to` |
| `<map>/loop_edges` | `nav_msgs.Odometry` | The loop closures, keyframe a → b, the same shape: pose = b seen from a in `keyframe_poses` (the ICP fit picked the pair and sets the covariance), covariance = rotation `pgo.loopRotVar`, translation the ICP's inlier RMSE² (the Map Editor's loop closure, mapping::pgo, searching at the solved poses: nearest older keyframe within `loopSearchRadius`, `loopTimeThresh` s apart, accepted under `loopScoreThresh`) |
| `<map>/scan_context` | `std_msgs.String` | JSON per keyframe: `{ keyframe, ts, ring_key, descriptor, rings, sectors, max_range_m, lidar_height_m, top_k, match_threshold, scan_reach_share, frame }`; `descriptor` = rings × sectors floats, row-major, GSC's Scan Context of the keyframe's cloud (made by GSC's own crate, `dimos-scan-context`), `max_range_m` the ring range used (0 asked = from the first keyframe's cloud, as GSC does). JSON keeps each f32 exact |
| `<map>/landmarks` | `gsc_msgs.LocationConstraint` | Each grouped AprilTag sighting (`april_tags`) placed in the world frame through the corrected tf: `to_id` = `apriltag/<marker id>` (dimos AprilTags' `landmark_prefix`), `frame_id` = the world frame, `map_id` = the map name, `kind` `apriltag`, pose = the tag in the world frame, covariance (GTSAM order, rotation first) diag(-1 × 3 = rotation unknown, 0.05² × 3), as dimos's AprilTags states a sighting; `constraint_instance_id` `apriltag/<id>#<map>/<k>`. `.db` pose columns = the pose; tags `to_id` |
| `<map>/calibration` | `std_msgs.String` | One JSON: `{ sigma, submap_resolution, samples, half_range, inlier_probability, right, wrong }`, GSC's relocalization confidence (made by GSC's own crate, `dimos_gsc_pgo::relocalization::calibration`; GSC refuses a premap without it). The premap's keyframes run through GSC's live candidate pipeline: each keyframe's scan context matches (top k outside its own submap span, under the match threshold, from scan context's yaw) fitted with GSC's premap ICP, kept when they pass its fitness gate, and labelled by the solved poses: `right` when the fit moves the scan's points (at the mean scan reach) less than GSC's search radius from the truth, else `wrong`; keyframes coarse to fine until each side holds about 1 / (1 - p)² (p GSC's accept probability), the keyframes' revisits adding right ones when short. Each value is a fit's mean TLS cost min(d²/σ², χ²₃(inlier_probability)) over its sampled points, `sigma` = 1.4826 · the median keyframe-to-neighbours gap. `cargo run --release -p mapping --example premap_calibration -- <recording> [map]` adds it to a premap made before v0.3.16 |

An `.mcap`'s channels also carry `premap.frame`, `premap.world_frame`, `premap.cloud_stream`, `premap.odometry_stream`
and `premap.scan_context_source` as metadata. A stream with nothing to write (no loops, no tags) is removed. The step
records what it ran with in `<map>/pipeline` (`premap`). No GPS yet: a recording with GPS would add its fixes as GSC's
`coordinate_factor` takes them (nav_msgs.Odometry, frame_id = the GPS world frame, child = the antenna's mount, at the
fix's time), for GSC to tie to the nearest premap keyframe through the odometry between (not built: no recording
with GPS to test on).

`<name>.rrd` (step 3, optional, beside the recording): the global map, the raw and corrected paths, each AprilTag as
its own pattern at its place (with its id), and the streams picked at the rates picked (color images at 2 Hz by
default, on a posed pinhole), all placed through the recording's tf.
