// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! PDF file writer — manages indirect objects, xref table, and file output.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::io::Write;

use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::pdf_objects::PdfObj;

/// A stream's data as the file holds it: compressed, where that makes it
/// smaller.
pub struct StreamData {
    bytes: Vec<u8>,
    deflated: bool,
}

impl StreamData {
    /// `data`, compressed if `compress` and it helps.
    pub fn new(data: &[u8], compress: bool) -> Self {
        if compress {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(data).unwrap();
            let mut bytes = enc.finish().unwrap();
            if bytes.len() < data.len() {
                bytes.shrink_to_fit();
                return Self {
                    bytes,
                    deflated: true,
                };
            }
        }
        Self {
            bytes: data.to_vec(),
            deflated: false,
        }
    }
}

/// A stream object: its dictionary, with the entries `data` needs, and `data`.
fn stream_bytes(mut dict_entries: Vec<(Vec<u8>, PdfObj)>, data: &StreamData) -> Vec<u8> {
    dict_entries.push((b"Length".to_vec(), PdfObj::Int(data.bytes.len() as i64)));
    if data.deflated {
        dict_entries.push((b"Filter".to_vec(), PdfObj::name("FlateDecode")));
    }
    let mut buf = Vec::new();
    PdfObj::Dict(dict_entries).write_to(&mut buf);
    buf.reserve_exact(data.bytes.len() + 32);
    buf.extend(b"\nstream\n");
    buf.extend(&data.bytes);
    buf.extend(b"\nendstream");
    buf
}

/// Manages PDF indirect objects and writes complete PDF files.
pub struct PdfWriter {
    /// Serialized bytes for each object, indexed by object number.
    /// Index 0 is unused (PDF object numbers start at 1).
    objects: Vec<Option<Vec<u8>>>,
    next_obj: u32,
    /// The streams [`add_stream`](Self::add_stream) wrote, by the hash of
    /// their bytes.
    streams: HashMap<u64, Vec<u32>>,
}

impl PdfWriter {
    pub fn new() -> Self {
        Self {
            objects: vec![None], // index 0 unused
            next_obj: 1,
            streams: HashMap::new(),
        }
    }

    /// Allocate an object number without setting its content yet.
    pub fn alloc_obj(&mut self) -> u32 {
        let n = self.next_obj;
        self.next_obj += 1;
        // Ensure the vector is large enough
        while self.objects.len() <= n as usize {
            self.objects.push(None);
        }
        n
    }

    /// Set the content of a previously allocated object.
    pub fn set_object(&mut self, num: u32, obj: &PdfObj) {
        let mut buf = Vec::new();
        obj.write_to(&mut buf);
        while self.objects.len() <= num as usize {
            self.objects.push(None);
        }
        self.objects[num as usize] = Some(buf);
    }

    /// Add a new object and return its number.
    pub fn add_object(&mut self, obj: &PdfObj) -> u32 {
        let n = self.alloc_obj();
        self.set_object(n, obj);
        n
    }

    /// True when an object number has had its content written via
    /// [`set_object`](Self::set_object).
    /// The form-fields writer uses this to skip emitting a parent
    /// field dict twice when multiple widgets contribute to the same
    /// container.
    pub fn is_object_set(&self, num: u32) -> bool {
        self.objects
            .get(num as usize)
            .map(|slot| slot.is_some())
            .unwrap_or(false)
    }

    /// Add a stream object with optional flate compression and return its
    /// number: that of the same stream added before, if there is one. A
    /// document repeats the image or the color profile of one page on others,
    /// and the file needs it once.
    pub fn add_stream(
        &mut self,
        dict_entries: Vec<(Vec<u8>, PdfObj)>,
        data: &[u8],
        compress: bool,
    ) -> u32 {
        self.add_stream_data(dict_entries, &StreamData::new(data, compress))
    }

    /// [`add_stream`](Self::add_stream) for data that is ready to write.
    pub fn add_stream_data(
        &mut self,
        dict_entries: Vec<(Vec<u8>, PdfObj)>,
        data: &StreamData,
    ) -> u32 {
        let bytes = stream_bytes(dict_entries, data);
        let mut hasher = DefaultHasher::new();
        hasher.write(&bytes);
        let hash = hasher.finish();
        let same = self.streams.get(&hash).and_then(|same_hash| {
            let same = |&&n: &&u32| self.objects[n as usize].as_ref() == Some(&bytes);
            same_hash.iter().find(same)
        });
        if let Some(&n) = same {
            return n;
        }
        let n = self.alloc_obj();
        self.objects[n as usize] = Some(bytes);
        self.streams.entry(hash).or_default().push(n);
        n
    }

    /// Write the complete PDF to a writer.
    pub fn write_pdf<W: Write>(
        &self,
        w: &mut W,
        catalog_ref: u32,
        info_ref: Option<u32>,
    ) -> std::io::Result<()> {
        let mut offset: usize = 0;
        let mut offsets: Vec<(u32, usize)> = Vec::new();

        // Header
        let header = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n";
        w.write_all(header)?;
        offset += header.len();

        // Objects
        for (i, obj_bytes) in self.objects.iter().enumerate() {
            if i == 0 {
                continue;
            }
            if let Some(bytes) = obj_bytes {
                offsets.push((i as u32, offset));
                let obj_header = format!("{} 0 obj\n", i);
                w.write_all(obj_header.as_bytes())?;
                offset += obj_header.len();
                w.write_all(bytes)?;
                offset += bytes.len();
                let footer = b"\nendobj\n";
                w.write_all(footer)?;
                offset += footer.len();
            }
        }

        // Cross-reference table
        let xref_offset = offset;
        let max_obj = offsets.iter().map(|(n, _)| *n).max().unwrap_or(0);
        let xref_header = format!("xref\n0 {}\n", max_obj + 1);
        w.write_all(xref_header.as_bytes())?;

        // Build offset map
        let mut offset_map: Vec<Option<usize>> = vec![None; (max_obj + 1) as usize];
        for &(num, off) in &offsets {
            offset_map[num as usize] = Some(off);
        }

        // Entry for object 0 (free)
        // Each xref entry must be exactly 20 bytes: 10+SP+5+SP+f/n+CR+LF
        w.write_all(b"0000000000 65535 f\r\n")?;
        for i in 1..=max_obj {
            if let Some(off) = offset_map[i as usize] {
                write!(w, "{:010} {:05} n\r\n", off, 0)?;
            } else {
                w.write_all(b"0000000000 00000 f\r\n")?;
            }
        }

        // Trailer
        let info_entry = match info_ref {
            Some(r) => format!(" /Info {} 0 R", r),
            None => String::new(),
        };
        write!(
            w,
            "trailer\n<</Size {} /Root {} 0 R{}>>\nstartxref\n{}\n%%EOF\n",
            max_obj + 1,
            catalog_ref,
            info_entry,
            xref_offset
        )?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(width: i64) -> Vec<(Vec<u8>, PdfObj)> {
        vec![(b"Width".to_vec(), PdfObj::Int(width))]
    }

    /// A stream is shared only with one whose dictionary and data are both
    /// the same.
    #[test]
    fn the_same_stream_is_written_once() {
        let mut writer = PdfWriter::new();
        let first = writer.add_stream(dict(4), b"samples", true);
        let other_data = writer.add_stream(dict(4), b"sample2", true);
        let other_dict = writer.add_stream(dict(5), b"samples", true);
        assert_eq!(writer.add_stream(dict(4), b"samples", true), first);
        let stored = StreamData::new(b"samples", true);
        assert_eq!(writer.add_stream_data(dict(4), &stored), first);
        assert_eq!([first, other_data, other_dict], [1, 2, 3]);
        assert_eq!(writer.alloc_obj(), 4);
    }
}
