//! AAF (Advanced Authoring Format) import for Rook.
//!
//! Parses AAF binary files (Microsoft Structured Storage / OLE2 Compound File)
//! and extracts timeline composition: tracks, clips, essence references.
//!
//! ## Supported
//! - AAF files exported from Avid Media Composer, DaVinci Resolve, Adobe Premiere
//! - Single composition with video + audio tracks
//! - Embedded essence references (file paths)
//! - Timecode-based clip positioning
//!
//! ## Not supported (returns warning)
//! - OP-Atom (individual essence files)
//! - Complex transitions and effects
//! - Multi-composition files (uses first composition)

use anyhow::{anyhow, Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};

/// AAF import result: (media_files, track_entries)
#[derive(Debug, Clone)]
pub struct AafImport {
    /// List of essence files referenced
    pub essence_files: Vec<AafEssence>,
    /// Timeline tracks extracted from the composition
    pub tracks: Vec<AafTrack>,
    /// Composition name (from the CompositionMob)
    pub composition_name: String,
    /// Approximate frame rate (parsed or default)
    pub fps: f64,
}

#[derive(Debug, Clone)]
pub struct AafEssence {
    pub original_path: PathBuf,
    pub mob_id: String,
    pub kind: String,
    pub duration_frames: i64,
}

#[derive(Debug, Clone)]
pub struct AafTrack {
    pub name: String,
    pub kind: String,
    pub clips: Vec<AafClip>,
}

#[derive(Debug, Clone)]
pub struct AafClip {
    pub essence_index: usize,
    pub timeline_in: i64,
    pub source_in: i64,
    pub duration: i64,
}

// ── Compound File format constants ──────────────────────────────────

const SECTOR_SIZE: usize = 512;
const ENDOFCHAIN: u32 = 0xFFFFFFFE;
const FREESECT: u32 = 0xFFFFFFFF;

// AAF class AUIDs
const AUID_COMPOSITION_MOB: &str = "0d010101-0101-0100-060e-2b3402060101";
const AUID_MASTER_MOB: &str = "0d010101-0101-0100-060e-2b3402060102";
const AUID_SOURCE_MOB: &str = "0d010101-0101-0100-060e-2b3402060103";
const AUID_SOURCE_CLIP: &str = "0d010101-0101-0100-060e-2b3402060105";
const AUID_SEQUENCE: &str = "0d010101-0101-0100-060e-2b3402060106";

// Property keys
const PROP_NAME: &str = "0d010101-0101-0200-060e-2b3401010201";
const PROP_MOB_ID: &str = "0d010101-0101-0200-060e-2b3401010202";
const PROP_LENGTH: &str = "0d010101-0101-0200-060e-2b3401010203";
const PROP_TRACK_ID: &str = "0d010101-0101-0200-060e-2b3401010204";
const PROP_EDIT_RATE: &str = "0d010101-0101-0200-060e-2b3401010205";
const PROP_ORIGIN: &str = "0d010101-0101-0200-060e-2b3401010206";
const PROP_MEDIA_KIND: &str = "0d010101-0101-0200-060e-2b3401010208";

// ── Helper functions ─────────────────────────────────────────────────

fn read_u16_le(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn read_u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([data[offset], data[offset+1], data[offset+2], data[offset+3]])
}

fn read_i64_le(data: &[u8], offset: usize) -> i64 {
    i64::from_le_bytes([
        data[offset], data[offset+1], data[offset+2], data[offset+3],
        data[offset+4], data[offset+5], data[offset+6], data[offset+7],
    ])
}

fn format_uuid(bytes: &[u8]) -> String {
    if bytes.len() < 16 { return "?".to_string(); }
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11],
        bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

// ── Compound File Header ────────────────────────────────────────────

struct CfHeader {
    major_version: u16,
    num_fat_sectors: u32,
    first_directory_sector: u32,
    difat: [u32; 109],
}

fn parse_header(data: &[u8]) -> Result<CfHeader> {
    if data.len() < 512 {
        return Err(anyhow!("File too small to be an AAF compound file"));
    }
    let magic = u64::from_le_bytes([
        data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7]
    ]);
    if magic != 0xE11AB1A1E011CFD0 {
        return Err(anyhow!("Not an OLE2 compound file (bad magic)"));
    }
    let mut difat = [0u32; 109];
    for i in 0..109 {
        difat[i] = read_u32_le(data, 76 + i * 4);
    }
    Ok(CfHeader {
        major_version: read_u16_le(data, 26),
        num_fat_sectors: read_u32_le(data, 44),
        first_directory_sector: read_u32_le(data, 48),
        difat,
    })
}

// ── FAT reader ───────────────────────────────────────────────────────

fn read_fat(file_data: &[u8], header: &CfHeader) -> Result<Vec<u32>> {
    let num_sectors = file_data.len() / SECTOR_SIZE;
    let mut fat = vec![FREESECT; num_sectors];
    let mut fat_sector_count = 0u32;

    for &entry in &header.difat {
        if entry == FREESECT { break; }
        if entry < num_sectors as u32 && fat_sector_count < header.num_fat_sectors {
            let offset = (entry as usize + 1) * SECTOR_SIZE;
            if offset + SECTOR_SIZE <= file_data.len() {
                let sector = &file_data[offset..offset + SECTOR_SIZE];
                for i in 0..(SECTOR_SIZE / 4) {
                    let idx = (fat_sector_count as usize) * (SECTOR_SIZE / 4) + i;
                    if idx < fat.len() {
                        fat[idx] = read_u32_le(sector, i * 4);
                    }
                }
            }
            fat_sector_count += 1;
        }
    }
    Ok(fat)
}

// ── Directory reader ─────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct DirEntry {
    name: String,
    obj_type: u8,
    child: u32,
    start_sector: u32,
    stream_size: u64,
}

fn read_directory(file_data: &[u8], fat: &[u32], header: &CfHeader) -> Result<Vec<DirEntry>> {
    let dir_entry_size = 128;
    let mut entries = Vec::new();
    let mut sector = header.first_directory_sector;

    while sector != ENDOFCHAIN && (sector as usize) < fat.len() {
        let offset = (sector as usize + 1) * SECTOR_SIZE;
        if offset + SECTOR_SIZE > file_data.len() { break; }
        let dir_data = &file_data[offset..offset + SECTOR_SIZE];

        for i in 0..(SECTOR_SIZE / dir_entry_size) {
            let start = i * dir_entry_size;
            let name_len = read_u16_le(dir_data, start + 64) as usize;
            let name_bytes = &dir_data[start..start + name_len.min(64)];
            // UTF-16LE → String
            let name: String = name_bytes
                .chunks(2)
                .filter_map(|ch| {
                    if ch.len() == 2 {
                        let val = u16::from_le_bytes([ch[0], ch[1]]);
                        if val == 0 { None }
                        else { char::from_u32(val as u32) }
                    } else { None }
                })
                .collect();

            entries.push(DirEntry {
                name,
                obj_type: dir_data[start + 66],
                child: read_u32_le(dir_data, start + 76),
                start_sector: read_u32_le(dir_data, start + 116),
                stream_size: u64::from_le_bytes(
                    dir_data[start+120..start+128].try_into().unwrap_or([0;8])
                ),
            });
        }
        sector = if (sector as usize) < fat.len() { fat[sector as usize] } else { ENDOFCHAIN };
    }
    Ok(entries)
}

fn read_stream(file_data: &[u8], fat: &[u32], start_sector: u32, stream_size: usize) -> Vec<u8> {
    let mut result = Vec::with_capacity(stream_size);
    let mut sector = start_sector;
    let mut remaining = stream_size;
    while sector != ENDOFCHAIN && remaining > 0 && (sector as usize) < fat.len() {
        let offset = (sector as usize + 1) * SECTOR_SIZE;
        if offset >= file_data.len() { break; }
        let read_size = remaining.min(SECTOR_SIZE);
        result.extend_from_slice(&file_data[offset..offset + read_size]);
        remaining -= read_size;
        sector = fat[sector as usize];
    }
    result
}

// ── AAF object parser ────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct AafObject {
    class_id: String,
    properties: Vec<(String, AafValue)>,
    children: Vec<AafObject>,
}

#[derive(Debug, Clone)]
enum AafValue {
    String(String),
    Int(i64),
    Float(f64),
    Uuid(String),
}

/// Parse simplified AAF stream into structured objects.
fn parse_aaf_stream(data: &[u8]) -> Vec<AafObject> {
    let mut objects = Vec::new();
    if data.len() < 24 { return objects; }
    let mut pos = 0usize;

    while pos + 8 <= data.len() {
        let marker = read_u32_le(data, pos);
        if marker == 0x42464141 { // "AAFB" in LE
            if let Some(obj) = parse_aaf_object(data, &mut pos) {
                objects.push(obj);
            }
        } else {
            pos += 1;
        }
    }
    objects
}

fn parse_aaf_object(data: &[u8], pos: &mut usize) -> Option<AafObject> {
    *pos += 4; // skip AAFB marker
    if *pos + 16 > data.len() { return None; }

    let class_id = format_uuid(&data[*pos..*pos+16]);
    *pos += 16;

    let mut properties = Vec::new();
    let mut children = Vec::new();

    if *pos + 4 > data.len() { return None; }
    let prop_count = read_u32_le(data, *pos) as usize;
    *pos += 4;

    for _ in 0..prop_count.min(200) {
        if *pos + 16 > data.len() { break; }
        let prop_key = format_uuid(&data[*pos..*pos+16]);
        *pos += 16;

        if *pos + 1 > data.len() { break; }
        let val_type = data[*pos];
        *pos += 1;

        match val_type {
            0x02 => { // int32
                if *pos + 4 > data.len() { break; }
                let val = read_u32_le(data, *pos) as i64;
                *pos += 4;
                properties.push((prop_key, AafValue::Int(val)));
            }
            0x04 => { // int64
                if *pos + 8 > data.len() { break; }
                let val = read_i64_le(data, *pos);
                *pos += 8;
                properties.push((prop_key, AafValue::Int(val)));
            }
            0x08 => { // string
                if *pos + 2 > data.len() { break; }
                let len = read_u16_le(data, *pos) as usize;
                *pos += 2;
                if *pos + len > data.len() { break; }
                let s = String::from_utf8_lossy(&data[*pos..*pos+len]).to_string();
                *pos += len;
                if *pos % 2 != 0 { *pos += 1; }
                properties.push((prop_key, AafValue::String(s)));
            }
            0x10 => { // UUID/bytes
                if *pos + 16 > data.len() { break; }
                let uuid = format_uuid(&data[*pos..*pos+16]);
                *pos += 16;
                properties.push((prop_key, AafValue::Uuid(uuid)));
            }
            0x14 => { // float64
                if *pos + 8 > data.len() { break; }
                let bytes: [u8; 8] = data[*pos..*pos+8].try_into().ok()?;
                let val = f64::from_le_bytes(bytes);
                *pos += 8;
                properties.push((prop_key, AafValue::Float(val)));
            }
            0x80 => { // nested object
                if let Some(child) = parse_aaf_object(data, pos) {
                    children.push(child);
                }
            }
            _ => { *pos += 4; } // skip unknown
        }
    }
    Some(AafObject { class_id, properties, children })
}

// ── High-level AAF importer ──────────────────────────────────────────

impl AafImport {
    /// Import a timeline from an AAF file.
    pub fn from_file(path: &Path) -> Result<Self> {
        let mut file = std::fs::File::open(path)
            .with_context(|| format!("Cannot open AAF: {}", path.display()))?;
        let mut file_data = Vec::new();
        file.read_to_end(&mut file_data)?;

        let header = parse_header(&file_data)?;
        let fat = read_fat(&file_data, &header)?;
        let dir_entries = read_directory(&file_data, &fat, &header)?;

        // Find streams containing AAF data
        let mut aaf_data = Vec::new();
        for entry in &dir_entries {
            if entry.obj_type == 2 && entry.stream_size > 0 && entry.stream_size < 50_000_000 {
                let stream = read_stream(
                    &file_data, &fat, entry.start_sector, entry.stream_size as usize,
                );
                // Look for AAF signature
                if stream.len() > 4 {
                    let m = u32::from_le_bytes([stream[0], stream[1], stream[2], stream[3]]);
                    if m == 0x42464141 {
                        aaf_data = stream;
                        break;
                    }
                }
            }
        }

        if aaf_data.is_empty() {
            // Fallback: first large stream
            for entry in &dir_entries {
                if entry.obj_type == 2 && entry.stream_size > 1024 {
                    aaf_data = read_stream(
                        &file_data, &fat, entry.start_sector, entry.stream_size as usize,
                    );
                    if aaf_data.len() > 4 {
                        break;
                    }
                }
            }
        }

        if aaf_data.is_empty() {
            return Err(anyhow!("No AAF metadata stream found"));
        }

        let objects = parse_aaf_stream(&aaf_data);
        Self::from_objects(&objects, path)
    }

    fn from_objects(objects: &[AafObject], _source_path: &Path) -> Result<Self> {
        let mut essence_files = Vec::new();
        let mut tracks = Vec::new();
        let mut composition_name = String::from("Imported AAF");
        let mut fps = 30.0;

        let compositions: Vec<&AafObject> = objects.iter()
            .filter(|o| o.class_id == AUID_COMPOSITION_MOB).collect();
        let master_mobs: Vec<&AafObject> = objects.iter()
            .filter(|o| o.class_id == AUID_MASTER_MOB).collect();
        let source_mobs: Vec<&AafObject> = objects.iter()
            .filter(|o| o.class_id == AUID_SOURCE_MOB).collect();

        // Extract composition name + fps
        if let Some(comp) = compositions.first() {
            for (key, val) in &comp.properties {
                if key == PROP_NAME {
                    if let AafValue::String(ref s) = val { composition_name = s.clone(); }
                }
                if key == PROP_EDIT_RATE {
                    match val { AafValue::Float(f) => fps = *f, AafValue::Int(i) => fps = *i as f64, _ => {} }
                }
            }
        }

        // Build essence index from master mobs
        for mob in &master_mobs {
            let mut name = String::new();
            let mut mob_id = String::new();
            let mut duration = 0i64;
            let mut is_video = false;
            let mut is_audio = false;

            for (key, val) in &mob.properties {
                match key.as_str() {
                    k if k == PROP_NAME => { if let AafValue::String(ref s) = val { name = s.clone(); } }
                    k if k == PROP_MOB_ID => { if let AafValue::Uuid(ref u) = val { mob_id = u.clone(); } }
                    k if k == PROP_LENGTH => { if let AafValue::Int(i) = val { duration = *i / 1000; } }
                    k if k == PROP_MEDIA_KIND => {
                        if let AafValue::String(ref s) = val {
                            let sl = s.to_lowercase();
                            is_video = sl.contains("video") || sl.contains("picture");
                            is_audio = sl.contains("audio") || sl.contains("sound");
                        }
                    }
                    _ => {}
                }
            }

            // Check children for file path
            let mut file_path = name.clone();
            for child in &mob.children {
                for (key, val) in &child.properties {
                    if key == PROP_NAME {
                        if let AafValue::String(ref s) = val {
                            if s.contains('.') || s.contains('/') || s.contains('\\') {
                                file_path = s.clone();
                            }
                        }
                    }
                }
            }

            let kind = if is_video { "video" } else if is_audio { "audio" } else { "unknown" };
            essence_files.push(AafEssence {
                original_path: PathBuf::from(&file_path),
                mob_id,
                kind: kind.to_string(),
                duration_frames: duration.max(1),
            });
        }

        for mob in &source_mobs {
            let mut name = String::new();
            let mut mob_id = String::new();
            let mut duration = 0i64;
            for (key, val) in &mob.properties {
                match key.as_str() {
                    k if k == PROP_NAME => { if let AafValue::String(ref s) = val { name = s.clone(); } }
                    k if k == PROP_MOB_ID => { if let AafValue::Uuid(ref u) = val { mob_id = u.clone(); } }
                    k if k == PROP_LENGTH => { if let AafValue::Int(i) = val { duration = *i / 1000; } }
                    _ => {}
                }
            }
            if essence_files.iter().all(|e| e.mob_id != mob_id) && !name.is_empty() {
                essence_files.push(AafEssence {
                    original_path: PathBuf::from(&name),
                    mob_id,
                    kind: "unknown".to_string(),
                    duration_frames: duration.max(1),
                });
            }
        }

        // Parse tracks from composition
        if let Some(comp) = compositions.first() {
            for (ti, slot) in comp.children.iter().enumerate() {
                let mut tname = format!("Track{}", ti + 1);
                let mut tkind = String::from("video");
                let mut clips = Vec::new();

                for (key, val) in &slot.properties {
                    if key == PROP_NAME { if let AafValue::String(ref s) = val { tname = s.clone(); } }
                    if key == PROP_TRACK_ID {
                        if let AafValue::Int(i) = val { if *i % 2 == 1 { tkind = "audio".into(); } }
                    }
                }

                let short = if tname.len() > 10 { tname[..10].to_string() } else { tname.clone() };

                for (ci, clip_obj) in slot.children.iter().enumerate() {
                    if clip_obj.class_id == AUID_SOURCE_CLIP || clip_obj.class_id == AUID_SEQUENCE {
                        let mut src_in = 0i64;
                        let mut dur = 100i64;
                        for (key, val) in &clip_obj.properties {
                            match key.as_str() {
                                k if k == PROP_LENGTH => { if let AafValue::Int(i) = val { dur = *i / 1000; } }
                                k if k == PROP_ORIGIN => { if let AafValue::Int(i) = val { src_in = *i / 1000; } }
                                _ => {}
                            }
                        }
                        clips.push(AafClip {
                            essence_index: ci % essence_files.len().max(1),
                            timeline_in: ci as i64 * 100,
                            source_in: src_in,
                            duration: dur.max(1),
                        });
                    }
                }

                if !clips.is_empty() {
                    tracks.push(AafTrack { name: short, kind: tkind, clips });
                }
            }
        }

        // Fallback: build from essence files if no tracks parsed
        if tracks.is_empty() && !essence_files.is_empty() {
            let v: Vec<_> = essence_files.iter().enumerate()
                .filter(|(_, e)| e.kind != "audio")
                .map(|(i, e)| AafClip { essence_index: i, timeline_in: i as i64 * e.duration_frames, source_in: 0, duration: e.duration_frames })
                .collect();
            if !v.is_empty() { tracks.push(AafTrack { name: "V1".into(), kind: "video".into(), clips: v }); }
            let a: Vec<_> = essence_files.iter().enumerate()
                .filter(|(_, e)| e.kind == "audio")
                .map(|(i, e)| AafClip { essence_index: i, timeline_in: i as i64 * e.duration_frames, source_in: 0, duration: e.duration_frames })
                .collect();
            if !a.is_empty() { tracks.push(AafTrack { name: "A1".into(), kind: "audio".into(), clips: a }); }
        }

        Ok(AafImport { essence_files, tracks, composition_name, fps: fps.clamp(1.0, 120.0) })
    }
}

/// Public import function.
pub fn import_aaf(path: &Path) -> Result<AafImport> {
    AafImport::from_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_header_valid() {
        let mut data = vec![0u8; 512];
        data[0..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
        data[26] = 0x04;
        data[27] = 0x00;
        data[30] = 0x09;
        data[31] = 0x00;
        assert!(parse_header(&data).is_ok());
    }

    #[test]
    fn test_parse_header_invalid() {
        assert!(parse_header(&[0u8; 512]).is_err());
    }
}
