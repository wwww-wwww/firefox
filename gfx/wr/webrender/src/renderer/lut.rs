use crate::device::Device;
use gleam::gl;
use std::cell::RefCell;
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Seek, SeekFrom};
use std::mem::size_of;
use std::path::PathBuf;
use std::rc::Rc;
use std::str;

extern crate qcms;
use qcms::Profile;
//use qcms::{DataType, Intent, Profile, Transform};

#[derive(Debug, Copy, Clone)]
pub struct LutData {
    pub id: gl::GLuint,
    pub limited: bool,
}

#[derive(Debug)]
pub struct Lut {
    // map of serialnumber to LutData
    pub lut_map: std::collections::HashMap<String, LutData>,
    pub lut_identity: LutData,
}

#[derive(Clone, Debug)]
pub enum LutError {
    CouldNotLoad,
}

#[rustfmt::skip]
const DEFAULT_LUT: [u8; 32] = [
    0x00, 0x00, 0x00, 0xc0,
    0x00, 0x03, 0xff, 0xc0,
    0x0f, 0xfc, 0x00, 0xc0,
    0xf0, 0xff, 0xff, 0xc0,
    0xf0, 0x00, 0x00, 0xff,
    0xf0, 0x03, 0xff, 0xff,
    0xff, 0xfc, 0x00, 0xff,
    0xff, 0xff, 0xff, 0xff,
];

const DEFAULT_LUT_WIDTH: i32 = 2;

#[repr(C, packed)]
pub struct MadVR3dlutHeader {
    signature: [u8; 4],
    file_version: i32,
    program_name: [u8; 32],
    program_version: i64,
    input_bit_depth: [i32; 3],
    input_color_encoding: i32,
    output_bit_depth: i32,
    output_color_encoding: i32,
    parameters_file_offset: i32,
    parameters_size: i32,
    lut_file_offset: i32,
    lut_compression_method: i32,
    lut_compressed_size: i32,
    lut_uncompressed_size: i32,
}

const MADVR_HEADSIZE: usize = size_of::<MadVR3dlutHeader>();

impl Lut {
    pub fn new(device: &mut Device, luts: String) -> Result<Lut, LutError> {
        info!("Create Lut");

        // decode luts; it is a map of serialnumber to path
        // example: serialnumber1*path/to/lut1|serialnumber2*"path/to/lut2"
        // split by | and then split by * then strip "

        let lut_paths: Vec<(String, PathBuf)> = luts
            .split('|')
            .filter_map(|s| {
                let mut parts = s.splitn(2, '*');
                let serial = parts.next()?.to_string();
                let path_str = parts.next()?.trim_matches('"');
                let path = PathBuf::from(path_str);
                Some((serial, path))
            })
            .collect();

        // create Lut with lut_map of serialnumber String to LutData using generate_lutdata(path)
        // loop over the lut_paths and generate LutData for each path, if it fails, use create_identity
        let mut lut_map: std::collections::HashMap<String, LutData> = std::collections::HashMap::new();
        for (serial, path) in lut_paths {
            match Lut::load_madvr_lut_data(path.clone()) {
                Ok((limited, data)) => {
                    match Lut::generate_lutdata(device, data, limited) {
                        Some(lut_data) => {
                            lut_map.insert(serial.clone(), lut_data);
                        }
                        None => {
                            warn!(
                                "Could not generate LUT data for serial: {}. Falling back to default LUT.",
                                serial
                            );
                            let identity = Lut::create_identity(device)?;
                            lut_map.insert(serial.clone(), identity);
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        "Could not load LUT data from path: {:?}. Error: {:?}. Falling back to default LUT.",
                        path, err
                    );
                    let identity = Lut::create_identity(device)?;
                    lut_map.insert(serial.clone(), identity);
                }
            }
        }

        let lut_id = match Lut::create_identity(device) {
            Ok(id) => id,
            Err(_) => return Err(LutError::CouldNotLoad),
        };
        let lut = Lut {
            lut_identity: lut_id,
            lut_map: lut_map,
        };

        Ok(lut)
    }

    fn generate_lutdata(device: &mut Device, data: Vec<u8>, limited: bool) -> Option<LutData> {
        match device.generate_3d_texture(256, 256, 256, &data).ok() {
            Some(id) => Some(LutData {
                id: id,
                limited: limited,
            }),
            None => None,
        }
    }

    pub fn create_identity(device: &mut Device) -> Result<LutData, LutError> {
        let lut_id = device.generate_3d_texture(
            DEFAULT_LUT_WIDTH,
            DEFAULT_LUT_WIDTH,
            DEFAULT_LUT_WIDTH,
            &DEFAULT_LUT,
        );
        let lut_id = match lut_id {
            Ok(id) => id,
            Err(_) => return Err(LutError::CouldNotLoad),
        };
        Ok(LutData {
            id: lut_id,
            limited: false,
        })
    }

    pub fn new_default(device: &mut Device) -> Result<Lut, LutError> {
        info!("Creating a new default LUT.");
        let lut_id = match Lut::create_identity(device) {
            Ok(id) => id,
            Err(_) => return Err(LutError::CouldNotLoad),
        };
        let lut = Lut {
            lut_identity: lut_id,
            lut_map: std::collections::HashMap::new(),
        };
        Ok(lut)
    }

    pub fn deinit(&mut self, device: &mut Device) {
        info!("3D lut is being deleted. Id: {:?}", self.lut_identity.id);
        device.delete_3d_texture(self.lut_identity.id);
        self.lut_map.iter().for_each(|(_, lut_data)| {
            info!("3D lut is being deleted. Id: {:?}", lut_data.id);
            device.delete_3d_texture(lut_data.id);
        });
        
    }

    fn load_madvr_lut_data(path: PathBuf) -> Result<(bool, Vec<u8>), Error> {
        let lut_num_elems = 256_usize.pow(3);
        let file = File::open(path);
        if file.is_err() {
            return Err(Error::new(ErrorKind::NotFound, "LUT file not found."));
        }
        let mut file = file.unwrap();
        let mut header_bytes: Vec<u8> = vec![0; MADVR_HEADSIZE];
        let bytes_read = file.read(&mut header_bytes)?;
        let (head, body, _tail) = unsafe { header_bytes.align_to::<MadVR3dlutHeader>() };
        if !head.is_empty() || bytes_read != MADVR_HEADSIZE {
            return Err(Error::new(ErrorKind::InvalidData, "LUT data not aligned."));
        }

        let header: &MadVR3dlutHeader = &body[0];

        if header.signature != *b"3DLT"
            || header.file_version != 1
            || header.input_bit_depth[0] != 8
            || header.input_bit_depth[1] != 8
            || header.input_bit_depth[2] != 8
            || header.input_color_encoding != 0
            || header.output_color_encoding != 0
            || header.output_bit_depth != 16
            || header.lut_compression_method != 0
            || header.lut_uncompressed_size as usize != lut_num_elems * 6
        {
            return Err(Error::new(ErrorKind::InvalidData, "Invalid LUT data."));
        }

        let mut parameters_bytes: Vec<u8> = vec![0; header.parameters_size as usize];
        file.seek(SeekFrom::Start(header.parameters_file_offset as u64))?;
        let bytes_read = file.read(&mut parameters_bytes)?;
        let limited = if bytes_read == header.parameters_size as usize {
            let mut parameters = str::from_utf8(&parameters_bytes).unwrap().lines();
            parameters.next();
            match parameters.next() {
                Some("Input_Range 0 255") => false,
                Some("Input_Range 16 235") => true,
                _ => true, // assume limited?
            }
        } else {
            true
        };

        let mut lut_gl: Vec<u8> = vec![0; lut_num_elems * 4];
        let mut lut_bytes: Vec<u8> = vec![0; lut_num_elems * 6];
        file.seek(SeekFrom::Start(header.lut_file_offset as u64))?;
        let bytes_read = file.read(&mut lut_bytes)?;
        if bytes_read != lut_num_elems * 6 {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "Unexpected end of LUT file.",
            ));
        }

        for i in 0 .. lut_num_elems {
            let r = i >> 16;
            let g = (i >> 8) & 0xFF;
            let b = i & 0xFF;
            let old_r: u32 = ((lut_bytes[i * 6 + 5] as u32) << 8) + (lut_bytes[i * 6 + 4] as u32);
            let new_r: u32 = old_r >> 6;
            let old_g: u32 = ((lut_bytes[i * 6 + 3] as u32) << 8) + (lut_bytes[i * 6 + 2] as u32);
            let new_g: u32 = old_g >> 6;
            let old_b: u32 = ((lut_bytes[i * 6 + 1] as u32) << 8) + (lut_bytes[i * 6 + 0] as u32);
            let new_b: u32 = old_b >> 6;

            let combined: u32 = 0xc0000000 + (new_b << 20) + (new_g << 10) + new_r;

            let new_loc = ((b << 16) + (g << 8) + r) * 4;
            lut_gl[new_loc + 3] = (combined >> 24) as u8;
            lut_gl[new_loc + 2] = (combined >> 16 & 0xFF) as u8;
            lut_gl[new_loc + 1] = (combined >> 8 & 0xFF) as u8;
            lut_gl[new_loc + 0] = (combined & 0xFF) as u8;
        }

        Ok((limited, lut_gl))
    }

    #[allow(dead_code)]
    fn icc_profile_from_path(file: &str) -> Box<Profile> {
        let path = std::path::PathBuf::from(file);
        let mut file = std::fs::File::open(path).unwrap();
        let mut data = Vec::new();
        file.read_to_end(&mut data).unwrap();
        Profile::new_from_slice(&data, false).unwrap()
    }
}

pub type SharedLut = Rc<RefCell<Lut>>;

#[derive(Debug)]
pub struct LutManager {
    lut: SharedLut,
}

impl LutManager {
    pub fn new(lut: &SharedLut) -> Self {
        LutManager {
            lut: Rc::clone(lut),
        }
    }

    pub fn get_lut(&self, serial: String) -> LutData {
        let lut = self.lut.borrow();
        lut.lut_map
            .get(&serial)
            .cloned()
            .unwrap_or(lut.lut_identity)
    }
}
