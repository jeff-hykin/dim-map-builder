//! dimos's LCM wire format for the handful of types a map needs: decode (what recordings hold) and encode (what the
//! Map Editor saves back). Every message starts with its 8-byte fingerprint; integers are big-endian; strings are a
//! u32 length (including a trailing NUL) then the bytes; LCM hoists array lengths to the front of a struct.
//! Reader and the decoders come from dim-live-viewer's server (msgs.rs).
use anyhow::{bail, Result};

pub const TF_TYPE: &str = "tf2_msgs.TFMessage";
pub const POINT_CLOUD2_TYPE: &str = "sensor_msgs.PointCloud2";
pub const ODOMETRY_TYPE: &str = "nav_msgs.Odometry";
pub const POSE_STAMPED_TYPE: &str = "geometry_msgs.PoseStamped";
pub const PATH_TYPE: &str = "nav_msgs.Path";
pub const OCCUPANCY_GRID_TYPE: &str = "nav_msgs.OccupancyGrid";
pub const STRING_TYPE: &str = "std_msgs.String";
pub const IMAGE_TYPE: &str = "sensor_msgs.Image";
pub const CAMERA_INFO_TYPE: &str = "sensor_msgs.CameraInfo";
pub const IMU_TYPE: &str = "sensor_msgs.Imu";

// From the generated dimos-lcm python types (`Type._get_packed_fingerprint()`).
pub const TF_FINGERPRINT: [u8; 8] = [0xc2, 0xb8, 0xa1, 0xc3, 0x3a, 0x89, 0x23, 0xec];
pub const POINT_CLOUD2_FINGERPRINT: [u8; 8] = [0xf5, 0xeb, 0x3d, 0xa1, 0xc2, 0x85, 0x31, 0x75];
pub const ODOMETRY_FINGERPRINT: [u8; 8] = [0x94, 0xe1, 0x7f, 0x94, 0x64, 0x8c, 0xf0, 0xe4];
pub const POSE_STAMPED_FINGERPRINT: [u8; 8] = [0x6a, 0x82, 0x69, 0x64, 0x58, 0xc2, 0x79, 0xa0];
pub const PATH_FINGERPRINT: [u8; 8] = [0xc3, 0xae, 0x62, 0xac, 0xb3, 0x57, 0x93, 0xe2];
pub const OCCUPANCY_GRID_FINGERPRINT: [u8; 8] = [0xe7, 0xdf, 0xd1, 0x79, 0xcd, 0xfc, 0x3b, 0x65];
pub const STRING_FINGERPRINT: [u8; 8] = [0x21, 0xbf, 0x37, 0x09, 0x9b, 0x9d, 0x5e, 0x15];
// read off recorded messages (a go2 / mid360 recording's color_image and camera_info)
pub const IMAGE_FINGERPRINT: [u8; 8] = [0x53, 0x5c, 0xfa, 0xce, 0x1f, 0x4f, 0x57, 0x17];
pub const CAMERA_INFO_FINGERPRINT: [u8; 8] = [0xaf, 0xb5, 0x01, 0xb0, 0x07, 0x07, 0xa0, 0x2a];
/// visualization_msgs.InteractiveMarkerUpdate: dimos's named locations (the whole list, each pose a place by name)
pub const INTERACTIVE_MARKER_UPDATE_FINGERPRINT: [u8; 8] = [0xe4, 0x98, 0x19, 0x0e, 0x02, 0x76, 0xd9, 0x3d];
pub const INTERACTIVE_MARKER_UPDATE_TYPE: &str = "visualization_msgs.InteractiveMarkerUpdate";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Header {
    pub stamp_sec: i32,
    pub stamp_nsec: i32,
    pub frame_id: String,
}

impl Header {
    pub fn at(ts: f64, frame_id: &str) -> Self {
        let sec = ts.floor();
        Header { stamp_sec: sec as i32, stamp_nsec: ((ts - sec) * 1e9).round().min(999_999_999.0) as i32, frame_id: frame_id.into() }
    }

    pub fn ts(&self) -> f64 {
        self.stamp_sec as f64 + self.stamp_nsec as f64 * 1e-9
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pose {
    pub position: [f64; 3],
    /// x, y, z, w
    pub orientation: [f64; 4],
}

impl Pose {
    pub const IDENTITY: Pose = Pose { position: [0.0; 3], orientation: [0.0, 0.0, 0.0, 1.0] };
}

#[derive(Debug, Clone, PartialEq)]
pub struct TfEdge {
    pub header: Header,
    pub child: String,
    pub translation: [f64; 3],
    pub rotation: [f64; 4],
}

#[derive(Debug, Clone, PartialEq)]
pub struct PointField {
    pub name: String,
    pub offset: u32,
    pub datatype: u8,
    pub count: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PointCloud2 {
    pub header: Header,
    pub height: u32,
    pub width: u32,
    pub fields: Vec<PointField>,
    pub is_bigendian: bool,
    pub point_step: u32,
    pub row_step: u32,
    pub data: Vec<u8>,
    pub is_dense: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Odometry {
    pub header: Header,
    pub child_frame_id: String,
    pub pose: Pose,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PoseStamped {
    pub header: Header,
    pub pose: Pose,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OccupancyGrid {
    pub header: Header,
    pub resolution: f32,
    pub width: u32,
    pub height: u32,
    /// the grid's cell (0, 0) corner in `header.frame_id`
    pub origin: Pose,
    /// row-major from the origin, -1 unknown, 0 free, 100 occupied
    pub data: Vec<i8>,
}

/// A camera frame: raw pixels (`rgb8`, `bgr8`, `mono8`, ...) or a compressed one (`jpeg`, `png`: width/height may be 0
/// until it's decoded).
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub header: Header,
    pub height: u32,
    pub width: u32,
    pub encoding: String,
    pub step: u32,
    pub data: Vec<u8>,
}

/// The intrinsics a camera publishes: K (row-major 3x3), the distortion model and its coefficients.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraInfo {
    pub header: Header,
    pub height: u32,
    pub width: u32,
    pub distortion_model: String,
    pub d: Vec<f64>,
    pub k: [f64; 9],
}

/// sensor_msgs.Imu's rates and accelerations, as recorded: rad/s, and m/s² (or g, from a Livox driver)
#[derive(Debug, Clone, PartialEq)]
pub struct Imu {
    pub header: Header,
    pub angular_velocity: [f64; 3],
    pub linear_acceleration: [f64; 3],
}

pub struct Reader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data, offset: 0 }
    }

    pub fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        if self.offset + count > self.data.len() {
            bail!("truncated message");
        }
        let slice = &self.data[self.offset..self.offset + count];
        self.offset += count;
        Ok(slice)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into()?))
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into()?))
    }

    pub fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_be_bytes(self.take(4)?.try_into()?))
    }

    pub fn f64(&mut self) -> Result<f64> {
        Ok(f64::from_be_bytes(self.take(8)?.try_into()?))
    }

    pub fn boolean(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }

    pub fn f64_array<const N: usize>(&mut self) -> Result<[f64; N]> {
        let mut values = [0.0; N];
        for value in values.iter_mut() {
            *value = self.f64()?;
        }
        Ok(values)
    }

    pub fn length(&mut self) -> Result<usize> {
        let length = self.i32()?;
        if length < 0 {
            bail!("negative lcm array length");
        }
        Ok(length as usize)
    }

    pub fn string(&mut self) -> Result<String> {
        let length = self.u32()? as usize;
        if length == 0 {
            bail!("zero-length lcm string");
        }
        let raw = self.take(length)?;
        Ok(String::from_utf8_lossy(&raw[..length - 1]).into_owned())
    }

    pub fn expect_fingerprint(&mut self, expected: &[u8; 8]) -> Result<()> {
        if self.take(8)? != expected {
            bail!("fingerprint mismatch");
        }
        Ok(())
    }
}

/// The leading `seq` is read and dropped.
pub fn read_header(reader: &mut Reader) -> Result<Header> {
    reader.i32()?;
    Ok(Header { stamp_sec: reader.i32()?, stamp_nsec: reader.i32()?, frame_id: reader.string()? })
}

fn read_pose(reader: &mut Reader) -> Result<Pose> {
    Ok(Pose { position: reader.f64_array()?, orientation: reader.f64_array()? })
}

pub fn fingerprint_of(payload: &[u8]) -> Option<[u8; 8]> {
    payload.get(..8).map(|bytes| bytes.try_into().unwrap())
}

/// Which of our types a payload is, from its fingerprint.
pub fn type_of(payload: &[u8]) -> Option<&'static str> {
    let fingerprint = fingerprint_of(payload)?;
    [
        (TF_FINGERPRINT, TF_TYPE),
        (POINT_CLOUD2_FINGERPRINT, POINT_CLOUD2_TYPE),
        (ODOMETRY_FINGERPRINT, ODOMETRY_TYPE),
        (POSE_STAMPED_FINGERPRINT, POSE_STAMPED_TYPE),
        (PATH_FINGERPRINT, PATH_TYPE),
        (OCCUPANCY_GRID_FINGERPRINT, OCCUPANCY_GRID_TYPE),
        (STRING_FINGERPRINT, STRING_TYPE),
        (IMAGE_FINGERPRINT, IMAGE_TYPE),
        (CAMERA_INFO_FINGERPRINT, CAMERA_INFO_TYPE),
    ]
    .into_iter()
    .find(|(print, _)| *print == fingerprint)
    .map(|(_, name)| name)
}

pub fn decode_tf(payload: &[u8]) -> Result<Vec<TfEdge>> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&TF_FINGERPRINT)?;
    let count = reader.i32()?;
    if !(0..=4096).contains(&count) {
        bail!("nonsense transform count");
    }
    let mut edges = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let header = read_header(&mut reader)?;
        let child = reader.string()?;
        edges.push(TfEdge { header, child, translation: reader.f64_array()?, rotation: reader.f64_array()? });
    }
    Ok(edges)
}

pub fn decode_point_cloud2(payload: &[u8]) -> Result<PointCloud2> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&POINT_CLOUD2_FINGERPRINT)?;
    let fields_length = reader.i32()?;
    let data_length = reader.i32()?;
    if !(0..=1024).contains(&fields_length) || data_length < 0 {
        bail!("nonsense point cloud lengths");
    }
    let header = read_header(&mut reader)?;
    let height = reader.i32()? as u32;
    let width = reader.i32()? as u32;
    let mut fields = Vec::with_capacity(fields_length as usize);
    for _ in 0..fields_length {
        fields.push(PointField { name: reader.string()?, offset: reader.i32()? as u32, datatype: reader.u8()?, count: reader.i32()? as u32 });
    }
    let is_bigendian = reader.boolean()?;
    let point_step = reader.i32()? as u32;
    let row_step = reader.i32()? as u32;
    let data = reader.take(data_length as usize)?.to_vec();
    let is_dense = reader.boolean()?;
    Ok(PointCloud2 { header, height, width, fields, is_bigendian, point_step, row_step, data, is_dense })
}

pub fn decode_odometry(payload: &[u8]) -> Result<Odometry> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&ODOMETRY_FINGERPRINT)?;
    Ok(Odometry { header: read_header(&mut reader)?, child_frame_id: reader.string()?, pose: read_pose(&mut reader)? })
}

pub fn decode_pose_stamped(payload: &[u8]) -> Result<PoseStamped> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&POSE_STAMPED_FINGERPRINT)?;
    Ok(PoseStamped { header: read_header(&mut reader)?, pose: read_pose(&mut reader)? })
}

/// sensor_msgs.Imu (its fingerprint isn't checked: nothing here writes one to compare with)
pub fn decode_imu(payload: &[u8]) -> Result<Imu> {
    let mut reader = Reader::new(payload);
    reader.take(8)?;
    let header = read_header(&mut reader)?;
    reader.f64_array::<4>()?;
    reader.f64_array::<9>()?;
    let angular_velocity = reader.f64_array()?;
    reader.f64_array::<9>()?;
    Ok(Imu { header, angular_velocity, linear_acceleration: reader.f64_array()? })
}

pub fn decode_string(payload: &[u8]) -> Result<String> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&STRING_FINGERPRINT)?;
    reader.string()
}

pub fn decode_occupancy_grid(payload: &[u8]) -> Result<OccupancyGrid> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&OCCUPANCY_GRID_FINGERPRINT)?;
    let length = reader.length()?;
    let header = read_header(&mut reader)?;
    reader.i32()?; // map_load_time
    reader.i32()?;
    let resolution = reader.f32()?;
    let width = reader.i32()? as u32;
    let height = reader.i32()? as u32;
    let origin = read_pose(&mut reader)?;
    let data = reader.take(length)?.iter().map(|byte| *byte as i8).collect();
    Ok(OccupancyGrid { header, resolution, width, height, origin, data })
}

pub fn decode_path(payload: &[u8]) -> Result<Vec<PoseStamped>> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&PATH_FINGERPRINT)?;
    let count = reader.length()?;
    read_header(&mut reader)?;
    (0..count).map(|_| Ok(PoseStamped { header: read_header(&mut reader)?, pose: read_pose(&mut reader)? })).collect()
}

pub fn decode_image(payload: &[u8]) -> Result<Image> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&IMAGE_FINGERPRINT)?;
    let length = reader.length()?;
    let header = read_header(&mut reader)?;
    let height = reader.i32()? as u32;
    let width = reader.i32()? as u32;
    let encoding = reader.string()?;
    reader.u8()?; // is_bigendian
    let step = reader.i32()? as u32;
    let data = reader.take(length)?.to_vec();
    Ok(Image { header, height, width, encoding, step, data })
}

pub fn decode_camera_info(payload: &[u8]) -> Result<CameraInfo> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&CAMERA_INFO_FINGERPRINT)?;
    let d_length = reader.length()?;
    if d_length > 64 {
        bail!("nonsense distortion length");
    }
    let header = read_header(&mut reader)?;
    let height = reader.i32()? as u32;
    let width = reader.i32()? as u32;
    let distortion_model = reader.string()?;
    let d = (0..d_length).map(|_| reader.f64()).collect::<Result<Vec<_>>>()?;
    let k = reader.f64_array()?;
    Ok(CameraInfo { header, height, width, distortion_model, d, k })
}

pub fn encode_image(image: &Image) -> Vec<u8> {
    let mut writer = Writer::new(&IMAGE_FINGERPRINT);
    writer.i32(image.data.len() as i32).header(&image.header).i32(image.height as i32).i32(image.width as i32).string(&image.encoding).u8(0).i32(image.step as i32);
    writer.bytes.extend_from_slice(&image.data);
    writer.bytes
}

/// R = identity, P = [K | 0], no binning, an empty region of interest.
pub fn encode_camera_info(info: &CameraInfo) -> Vec<u8> {
    let mut writer = Writer::new(&CAMERA_INFO_FINGERPRINT);
    writer.i32(info.d.len() as i32).header(&info.header).i32(info.height as i32).i32(info.width as i32).string(&info.distortion_model);
    for value in &info.d {
        writer.f64(*value);
    }
    for value in info.k {
        writer.f64(value);
    }
    for value in [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0] {
        writer.f64(value);
    }
    let k = info.k;
    for value in [k[0], k[1], k[2], 0.0, k[3], k[4], k[5], 0.0, k[6], k[7], k[8], 0.0] {
        writer.f64(value);
    }
    writer.i32(0).i32(0);
    writer.i32(0).i32(0).i32(0).i32(0).u8(0); // roi: x_offset, y_offset, height, width, do_rectify
    writer.bytes
}

pub fn encode_pose_stamped(value: &PoseStamped) -> Vec<u8> {
    let mut writer = Writer::new(&POSE_STAMPED_FINGERPRINT);
    writer.header(&value.header).pose(&value.pose);
    writer.bytes
}

/// nav_msgs.Odometry with zero covariances and twist.
pub fn encode_odometry(value: &Odometry) -> Vec<u8> {
    encode_odometry_with_covariance(value, &[0.0; 36])
}

/// nav_msgs.Odometry with a pose covariance (6x6 row-major, ROS order x y z rx ry rz) and zero twist.
pub fn encode_odometry_with_covariance(value: &Odometry, covariance: &[f64; 36]) -> Vec<u8> {
    let mut writer = Writer::new(&ODOMETRY_FINGERPRINT);
    writer.header(&value.header).string(&value.child_frame_id).pose(&value.pose);
    for v in covariance {
        writer.f64(*v);
    }
    for _ in 0..(6 + 36) {
        writer.f64(0.0);
    }
    writer.bytes
}

/// Builds an LCM message.
#[derive(Default)]
pub struct Writer {
    pub bytes: Vec<u8>,
}

impl Writer {
    pub fn new(fingerprint: &[u8; 8]) -> Self {
        Writer { bytes: fingerprint.to_vec() }
    }

    pub fn i32(&mut self, value: i32) -> &mut Self {
        self.bytes.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn u8(&mut self, value: u8) -> &mut Self {
        self.bytes.push(value);
        self
    }

    pub fn f32(&mut self, value: f32) -> &mut Self {
        self.bytes.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn f64(&mut self, value: f64) -> &mut Self {
        self.bytes.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn string(&mut self, value: &str) -> &mut Self {
        self.bytes.extend_from_slice(&(value.len() as u32 + 1).to_be_bytes());
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
        self
    }

    pub fn header(&mut self, header: &Header) -> &mut Self {
        self.i32(0).i32(header.stamp_sec).i32(header.stamp_nsec).string(&header.frame_id)
    }

    pub fn pose(&mut self, pose: &Pose) -> &mut Self {
        for value in pose.position.iter().chain(pose.orientation.iter()) {
            self.f64(*value);
        }
        self
    }
}

/// An x, y, z float32 cloud (plus an optional float32 `intensity`).
pub fn encode_xyz_cloud(header: &Header, points: &[[f32; 3]], intensity: Option<&[f32]>) -> Vec<u8> {
    encode_xyz_with(header, points, intensity.map(|values| ("intensity", values)))
}

/// An xyz cloud with PCL's packed `rgb` field (a FLOAT32 whose bits are 0x00RRGGBB), what dimos and rviz color by.
/// A voxel no camera saw (alpha 0) is written neutral gray.
pub fn encode_xyz_rgb_cloud(header: &Header, points: &[[f32; 3]], colors: &[[u8; 4]]) -> Vec<u8> {
    let packed: Vec<f32> = colors.iter().map(|c| if c[3] == 0 { [128, 128, 128] } else { [c[0], c[1], c[2]] }).map(|[r, g, b]| f32::from_bits(u32::from_be_bytes([0, r, g, b]))).collect();
    encode_xyz_with(header, points, Some(("rgb", &packed)))
}

fn encode_xyz_with(header: &Header, points: &[[f32; 3]], extra: Option<(&str, &[f32])>) -> Vec<u8> {
    let step: u32 = if extra.is_some() { 16 } else { 12 };
    let mut fields = vec![("x", 0u32), ("y", 4), ("z", 8)];
    if let Some((name, _)) = extra {
        fields.push((name, 12));
    }
    let mut data = Vec::with_capacity(points.len() * step as usize);
    for (index, point) in points.iter().enumerate() {
        for value in point {
            data.extend_from_slice(&value.to_le_bytes());
        }
        if let Some((_, values)) = extra {
            data.extend_from_slice(&values[index].to_le_bytes());
        }
    }
    let mut writer = Writer::new(&POINT_CLOUD2_FINGERPRINT);
    writer.i32(fields.len() as i32).i32(data.len() as i32).header(header).i32(1).i32(points.len() as i32);
    for (name, offset) in fields {
        writer.string(name).i32(offset as i32).u8(7).i32(1); // 7 = FLOAT32
    }
    writer.u8(0).i32(step as i32).i32((step as usize * points.len()) as i32);
    writer.bytes.extend_from_slice(&data);
    writer.u8(1);
    writer.bytes
}

impl PointCloud2 {
    /// The packed `rgb` (or `rgba`) field as RGBA (alpha 255), when the cloud has one (little-endian clouds only).
    pub fn rgb(&self) -> Option<Vec<[u8; 4]>> {
        let field = self.fields.iter().find(|f| f.name == "rgb" || f.name == "rgba")?;
        if self.is_bigendian || self.point_step == 0 {
            return None;
        }
        let (offset, step) = (field.offset as usize, self.point_step as usize);
        Some(self.data.chunks_exact(step).map(|point| {
            let [_, r, g, b] = u32::from_le_bytes(point[offset..offset + 4].try_into().unwrap()).to_be_bytes();
            [r, g, b, 255]
        }).collect())
    }
}

/// Any PointCloud2 (its own fields, e.g. a lidar's per-point `offset_time`), as `encode_xyz_cloud` lays one out.
pub fn encode_point_cloud2(cloud: &PointCloud2) -> Vec<u8> {
    let mut writer = Writer::new(&POINT_CLOUD2_FINGERPRINT);
    writer.i32(cloud.fields.len() as i32).i32(cloud.data.len() as i32).header(&cloud.header).i32(cloud.height as i32).i32(cloud.width as i32);
    for field in &cloud.fields {
        writer.string(&field.name).i32(field.offset as i32).u8(field.datatype).i32(field.count as i32);
    }
    writer.u8(cloud.is_bigendian as u8).i32(cloud.point_step as i32).i32(cloud.row_step as i32);
    writer.bytes.extend_from_slice(&cloud.data);
    writer.u8(cloud.is_dense as u8);
    writer.bytes
}

pub fn encode_string(value: &str) -> Vec<u8> {
    let mut writer = Writer::new(&STRING_FINGERPRINT);
    writer.string(value);
    writer.bytes
}

pub fn encode_occupancy_grid(grid: &OccupancyGrid) -> Vec<u8> {
    let mut writer = Writer::new(&OCCUPANCY_GRID_FINGERPRINT);
    writer.i32(grid.data.len() as i32).header(&grid.header).i32(grid.header.stamp_sec).i32(grid.header.stamp_nsec);
    writer.f32(grid.resolution).i32(grid.width as i32).i32(grid.height as i32).pose(&grid.origin);
    writer.bytes.extend(grid.data.iter().map(|cell| *cell as u8));
    writer.bytes
}

pub fn encode_path(header: &Header, poses: &[PoseStamped]) -> Vec<u8> {
    let mut writer = Writer::new(&PATH_FINGERPRINT);
    writer.i32(poses.len() as i32).header(header);
    for pose in poses {
        writer.header(&pose.header).pose(&pose.pose);
    }
    writer.bytes
}

/// One of dimos's named locations: a name at a pose in `frame_id`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NamedLocation {
    pub name: String,
    pub frame_id: String,
    pub position: [f64; 3],
    pub orientation: [f64; 4],
}

/// The named locations in an InteractiveMarkerUpdate (its poses; dimos sends no markers or erases with them).
pub fn decode_named_locations(payload: &[u8]) -> Result<Vec<NamedLocation>> {
    let mut reader = Reader::new(payload);
    reader.expect_fingerprint(&INTERACTIVE_MARKER_UPDATE_FINGERPRINT)?;
    let (markers, poses, _erases) = (reader.length()?, reader.length()?, reader.length()?);
    if markers > 0 {
        bail!("an InteractiveMarkerUpdate with markers isn't a named locations list");
    }
    reader.string()?; // server_id
    reader.take(8)?; // seq_num
    reader.u8()?; // type
    (0..poses)
        .map(|_| {
            let header = read_header(&mut reader)?;
            let pose = read_pose(&mut reader)?;
            Ok(NamedLocation { name: reader.string()?, frame_id: header.frame_id, position: pose.position, orientation: pose.orientation })
        })
        .collect()
}

/// The whole list as dimos's named locations (an InteractiveMarkerUpdate of poses), stamped `header`'s time.
pub fn encode_named_locations(header: &Header, server_id: &str, locations: &[NamedLocation]) -> Vec<u8> {
    let mut writer = Writer::new(&INTERACTIVE_MARKER_UPDATE_FINGERPRINT);
    writer.i32(0).i32(locations.len() as i32).i32(0).string(server_id);
    writer.bytes.extend_from_slice(&0i64.to_be_bytes());
    writer.u8(1);
    for location in locations {
        let stamped = Header { frame_id: location.frame_id.clone(), ..header.clone() };
        writer.header(&stamped).pose(&Pose { position: location.position, orientation: location.orientation }).string(&location.name);
    }
    writer.bytes
}

pub fn encode_tf(edges: &[TfEdge]) -> Vec<u8> {
    let mut writer = Writer::new(&TF_FINGERPRINT);
    writer.i32(edges.len() as i32);
    for edge in edges {
        writer.header(&edge.header).string(&edge.child);
        for value in edge.translation.iter().chain(edge.rotation.iter()) {
            writer.f64(*value);
        }
    }
    writer.bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// dimos's own bytes: InteractiveMarkerUpdate([named_pose("kitchen", PoseStamped(ts=1700000000.5, frame_id="map",
    /// position=[1, 2, 0], orientation=[0, 0, 0.7071067811865476, 0.7071067811865476])), named_pose("dock",
    /// PoseStamped(ts=1700000001.0, frame_id="map", position=[-3.5, 0.25, 0.1]))], server_id="NamedLocations", seq_num=7)
    const DIMOS_NAMED_LOCATIONS: &str = "e498190e0276d93d0000000000000002000000000000000f4e616d65644c6f636174696f6e7300000000000000000701000000016553f1001dcd6500000000046d6170003ff000000000000040000000000000000000000000000000000000000000000000000000000000003fe6a09e667f3bcd3fe6a09e667f3bcd000000086b69746368656e00000000016553f10100000000000000046d617000c00c0000000000003fd00000000000003fb999999999999a0000000000000000000000000000000000000000000000003ff000000000000000000005646f636b00";

    #[test]
    fn named_locations_read_dimos_bytes_and_round_trip() {
        let bytes: Vec<u8> = (0..DIMOS_NAMED_LOCATIONS.len()).step_by(2).map(|i| u8::from_str_radix(&DIMOS_NAMED_LOCATIONS[i..i + 2], 16).unwrap()).collect();
        let locations = decode_named_locations(&bytes).unwrap();
        assert_eq!(locations.iter().map(|l| (l.name.as_str(), l.frame_id.as_str(), l.position)).collect::<Vec<_>>(), vec![("kitchen", "map", [1.0, 2.0, 0.0]), ("dock", "map", [-3.5, 0.25, 0.1])]);
        assert_eq!(locations[0].orientation, [0.0, 0.0, 0.7071067811865476, 0.7071067811865476]);
        let again = decode_named_locations(&encode_named_locations(&Header::at(5.0, "x"), "map_builder", &locations)).unwrap();
        assert_eq!(again, locations);
    }

    #[test]
    fn round_trips() {
        let header = Header::at(12.25, "world");
        assert!((header.ts() - 12.25).abs() < 1e-9);
        let points = [[1.0, 2.0, 3.0], [-1.0, 0.5, 0.0]];
        let cloud = decode_point_cloud2(&encode_xyz_cloud(&header, &points, Some(&[0.5, 1.0]))).unwrap();
        assert_eq!(cloud.header, header);
        assert_eq!((cloud.width, cloud.point_step, cloud.fields.len()), (2, 16, 4));
        assert_eq!(decode_string(&encode_string("{\"a\":1}")).unwrap(), "{\"a\":1}");
        let grid = OccupancyGrid {
            header: header.clone(),
            resolution: 0.05,
            width: 2,
            height: 1,
            origin: Pose { position: [1.0, 2.0, 0.0], orientation: [0.0, 0.0, 0.0, 1.0] },
            data: vec![-1, 100],
        };
        assert_eq!(decode_occupancy_grid(&encode_occupancy_grid(&grid)).unwrap(), grid);
        let poses = vec![PoseStamped { header: header.clone(), pose: Pose::IDENTITY }];
        assert_eq!(decode_path(&encode_path(&header, &poses)).unwrap(), poses);
        let edges = vec![TfEdge { header, child: "base_link".into(), translation: [1.0, 0.0, 0.0], rotation: [0.0, 0.0, 0.0, 1.0] }];
        assert_eq!(decode_tf(&encode_tf(&edges)).unwrap(), edges);
        assert_eq!(type_of(&encode_tf(&edges)), Some(TF_TYPE));
        let image = Image { header: Header::at(3.5, "camera_optical"), height: 2, width: 3, encoding: "rgb8".into(), step: 9, data: (0..18).collect() };
        assert_eq!(decode_image(&encode_image(&image)).unwrap(), image);
        let info = CameraInfo { header: Header::at(1.0, "camera_optical"), height: 720, width: 1280, distortion_model: "plumb_bob".into(), d: vec![0.1, -0.2, 0.0, 0.0, 0.01], k: [800.0, 0.0, 640.0, 0.0, 801.0, 360.0, 0.0, 0.0, 1.0] };
        assert_eq!(decode_camera_info(&encode_camera_info(&info)).unwrap(), info);
        let pose = PoseStamped { header: Header::at(2.0, "camera_optical"), pose: Pose { position: [0.1, 0.2, 0.9], orientation: [0.0, 0.0, 0.0, 1.0] } };
        assert_eq!(decode_pose_stamped(&encode_pose_stamped(&pose)).unwrap(), pose);
        let odometry = Odometry { header: Header::at(2.0, "odom"), child_frame_id: "lidar".into(), pose: pose.pose };
        assert_eq!(decode_odometry(&encode_odometry(&odometry)).unwrap(), odometry);
    }
}

/// gsc_msgs.LocationConstraint: a location (`to_id`, e.g. `apriltag/21`) seen from `frame_id` at `pose`.
pub const LOCATION_CONSTRAINT_TYPE: &str = "gsc_msgs.LocationConstraint";

/// dimos's gsc_msgs.LocationConstraint (its own big-endian codec, no LCM fingerprint).
#[derive(Debug, Clone, PartialEq)]
pub struct LocationConstraint {
    pub ts: f64,
    pub to_id: String,
    pub frame_id: String,
    pub constraint_instance_id: String,
    pub pose: Pose,
    /// 6x6 row-major, GTSAM tangent order [rotation(3), translation(3)]; a negative rotation variance = unknown
    pub covariance: [f64; 36],
    pub map_id: String,
    pub kind: String,
}

/// `LocationConstraint.lcm_encode` (dimos/msgs/gsc_msgs/LocationConstraint.py), byte for byte.
pub fn encode_location_constraint(value: &LocationConstraint) -> Vec<u8> {
    let mut bytes = value.ts.to_be_bytes().to_vec();
    let text = |bytes: &mut Vec<u8>, text: &str| {
        bytes.extend_from_slice(&(text.len() as u32).to_be_bytes());
        bytes.extend_from_slice(text.as_bytes());
    };
    for part in [&value.to_id, &value.frame_id, &value.constraint_instance_id] {
        text(&mut bytes, part);
    }
    for v in value.pose.position.iter().chain(value.pose.orientation.iter()).chain(value.covariance.iter()) {
        bytes.extend_from_slice(&v.to_be_bytes());
    }
    text(&mut bytes, &value.map_id);
    text(&mut bytes, &value.kind);
    bytes
}

pub fn decode_location_constraint(payload: &[u8]) -> Result<LocationConstraint> {
    let mut at = 0usize;
    let mut take = move |n: usize| -> Result<&[u8]> {
        let slice = payload.get(at..at + n).ok_or_else(|| anyhow::anyhow!("LocationConstraint cut short"))?;
        at += n;
        Ok(slice)
    };
    let f64_at = |b: &[u8]| f64::from_be_bytes(b.try_into().unwrap());
    let ts = f64_at(take(8)?);
    let mut texts = Vec::new();
    for _ in 0..3 {
        let n = u32::from_be_bytes(take(4)?.try_into().unwrap()) as usize;
        texts.push(String::from_utf8(take(n)?.to_vec())?);
    }
    let mut numbers = [0.0f64; 43];
    for v in numbers.iter_mut() {
        *v = f64_at(take(8)?);
    }
    let mut tail = Vec::new();
    for _ in 0..2 {
        match take(4) {
            Ok(b) => {
                let n = u32::from_be_bytes(b.try_into().unwrap()) as usize;
                tail.push(String::from_utf8(take(n)?.to_vec())?);
            }
            Err(_) => tail.push(String::new()),
        }
    }
    let [to_id, frame_id, constraint_instance_id]: [String; 3] = texts.try_into().unwrap();
    let [map_id, kind]: [String; 2] = tail.try_into().unwrap();
    Ok(LocationConstraint {
        ts,
        to_id,
        frame_id,
        constraint_instance_id,
        pose: Pose { position: numbers[0..3].try_into().unwrap(), orientation: numbers[3..7].try_into().unwrap() },
        covariance: numbers[7..43].try_into().unwrap(),
        map_id,
        kind,
    })
}

#[cfg(test)]
mod location_constraint_tests {
    use super::*;

    /// Python's `LocationConstraint(...).lcm_encode().hex()` for the same message (dimos jeff/feat/gsc_closure_candidates).
    const PYTHON: &str = "41da878b244766cf0000000b617072696c7461672f3231000000036d617000000013617072696c7461672f3231237072656d6170303ff8000000000000c0000000000000003fd0000000000000000000000000000000000000000000003fe6a09e667f3bcd3fe6a09e667f3bcdbff0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000bff0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000bff00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000003f647ae147ae147b0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000003f647ae147ae147b0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000003f647ae147ae147b00000002763100000008617072696c746167";

    #[test]
    fn location_constraint_matches_dimos_bytes_and_round_trips() {
        let mut covariance = [0.0; 36];
        for (i, v) in [-1.0, -1.0, -1.0, 0.0025, 0.0025, 0.0025].into_iter().enumerate() {
            covariance[i * 7] = v;
        }
        let half = 0.5f64.sqrt();
        let message = LocationConstraint {
            ts: 1780362385.11565,
            to_id: "apriltag/21".into(),
            frame_id: "map".into(),
            constraint_instance_id: "apriltag/21#premap0".into(),
            pose: Pose { position: [1.5, -2.0, 0.25], orientation: [0.0, 0.0, half, half] },
            covariance,
            map_id: "v1".into(),
            kind: "apriltag".into(),
        };
        let bytes = encode_location_constraint(&message);
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, PYTHON);
        assert_eq!(decode_location_constraint(&bytes).unwrap(), message);
    }

    #[test]
    fn odometry_carries_its_covariance() {
        let mut covariance = [0.0; 36];
        covariance[0] = 0.25;
        covariance[35] = 4.0;
        let odometry = Odometry { header: Header::at(3.5, "keyframe/0"), child_frame_id: "keyframe/1".into(), pose: Pose { position: [1.0, 0.0, 0.0], orientation: [0.0, 0.0, 0.0, 1.0] } };
        let bytes = encode_odometry_with_covariance(&odometry, &covariance);
        assert_eq!(decode_odometry(&bytes).unwrap(), odometry);
        // the pose covariance follows the pose: header (4 + 4 + 4 + string) + child string + 7 f64s
        let at = 8 + 12 + 4 + "keyframe/0".len() + 1 + 4 + "keyframe/1".len() + 1 + 56;
        assert_eq!(f64::from_be_bytes(bytes[at..at + 8].try_into().unwrap()), 0.25);
        assert_eq!(f64::from_be_bytes(bytes[at + 35 * 8..at + 36 * 8].try_into().unwrap()), 4.0);
    }
}
