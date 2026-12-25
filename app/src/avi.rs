//! Minimal pure-Rust Motion-JPEG AVI (RIFF) muxer.
//!
//! Layout written:
//!   RIFF ('AVI ')
//!     LIST hdrl
//!       avih (main AVI header)
//!       LIST strl
//!         strh (stream header, 'vids' / 'MJPG')
//!         strf (BITMAPINFOHEADER)
//!     LIST movi
//!       [00db chunk][00db chunk]...
//!     idx1 (index of chunks)
//!
//! Odd frame dimensions are handled by rounding the stored bitmap width/height
//! up to even values and padding the JPEG payload with a trailing zero byte
//! when the chunk length is odd (chunks must be word-aligned in RIFF).

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

const FOURCC_RIFF: &[u8; 4] = b"RIFF";
const FOURCC_AVI: &[u8; 4] = b"AVI ";
const FOURCC_LIST: &[u8; 4] = b"LIST";
const FOURCC_HDRL: &[u8; 4] = b"hdrl";
const FOURCC_AVIH: &[u8; 4] = b"avih";
const FOURCC_STRL: &[u8; 4] = b"strl";
const FOURCC_STRH: &[u8; 4] = b"strh";
const FOURCC_STRF: &[u8; 4] = b"strf";
const FOURCC_MOVI: &[u8; 4] = b"movi";
const FOURCC_IDX1: &[u8; 4] = b"idx1";
const FOURCC_VIDS: &[u8; 4] = b"vids";
const FOURCC_MJPG: &[u8; 4] = b"MJPG";
const FOURCC_00DB: &[u8; 4] = b"00db";

/// One entry of the `idx1` chunk index.
#[derive(Clone, Copy, Debug)]
struct IndexEntry {
    /// Offset relative to the start of the `movi` LIST data (i.e. relative to
    /// the first chunk's fourcc).
    offset: u32,
    size: u32,
}

/// Writes a Motion-JPEG AVI file incrementally.
pub struct AviWriter {
    file: File,
    #[allow(dead_code)]
    width: u32,
    #[allow(dead_code)]
    height: u32,
    fps: u32,
    frame_count: u32,
    max_chunk_size: u32,
    movi_list_size_pos: u64,
    movi_data_start: u64,
    index: Vec<IndexEntry>,
    finished: bool,
}

impl AviWriter {
    /// Create a new AVI file at `path` with the given frame dimensions and
    /// frame rate. The header is written immediately; the RIFF/LIST sizes are
    /// patched in `finish()`.
    pub fn new<P: AsRef<Path>>(path: P, width: u32, height: u32, fps: u32) -> io::Result<AviWriter> {
        let mut file = File::create(path)?;
        let fps = fps.max(1);

        // Round odd dimensions up to even values for the bitmap header.
        let bw = even_up(width);
        let bh = even_up(height);

        // --- RIFF header placeholder ---
        write_fourcc(&mut file, FOURCC_RIFF)?;
        let _ = file.stream_position()?;
        write_u32(&mut file, 0)?; // patched in finish()
        write_fourcc(&mut file, FOURCC_AVI)?;

        // --- LIST hdrl ---
        write_fourcc(&mut file, FOURCC_LIST)?;
        let hdrl_size_pos = file.stream_position()?;
        write_u32(&mut file, 0)?; // patched below once content is known
        write_fourcc(&mut file, FOURCC_HDRL)?;

        // --- avih ---
        write_fourcc(&mut file, FOURCC_AVIH)?;
        write_u32(&mut file, 56)?; // chunk size
        write_u32(&mut file, 0)?; // dwMicroSecPerFrame (patched in finish)
        write_u32(&mut file, 0)?; // dwMaxBytesPerSec (patched in finish)
        write_u32(&mut file, 0)?; // dwPaddingGranularity
        write_u32(&mut file, 0)?; // dwFlags (patched in finish: AVIF_HASINDEX)
        write_u32(&mut file, 0)?; // dwTotalFrames (patched in finish)
        write_u32(&mut file, 0)?; // dwInitialFrames
        write_u32(&mut file, 1)?; // dwStreams
        write_u32(&mut file, 0)?; // dwSuggestedBufferSize (patched in finish)
        write_u32(&mut file, bw)?; // dwWidth
        write_u32(&mut file, bh)?; // dwHeight
        write_u32(&mut file, 0)?; // dwReserved[0]
        write_u32(&mut file, 0)?; // dwReserved[1]
        write_u32(&mut file, 0)?; // dwReserved[2]
        write_u32(&mut file, 0)?; // dwReserved[3]

        // --- LIST strl ---
        write_fourcc(&mut file, FOURCC_LIST)?;
        let strl_size_pos = file.stream_position()?;
        write_u32(&mut file, 0)?; // patched below
        write_fourcc(&mut file, FOURCC_STRL)?;

        // --- strh ---
        write_fourcc(&mut file, FOURCC_STRH)?;
        write_u32(&mut file, 56)?; // chunk size
        write_fourcc(&mut file, FOURCC_VIDS)?; // fccType
        write_fourcc(&mut file, FOURCC_MJPG)?; // fccHandler
        write_u32(&mut file, 0)?; // dwFlags
        write_u32(&mut file, 0)?; // dwPriority
        write_u32(&mut file, 0)?; // dwInitialFrames
        write_u32(&mut file, 1)?; // dwScale
        write_u32(&mut file, fps)?; // dwRate
        write_u32(&mut file, 0)?; // dwStart
        write_u32(&mut file, 0)?; // dwLength (patched in finish)
        write_u32(&mut file, 0)?; // dwSuggestedBufferSize (patched in finish)
        write_u32(&mut file, 0)?; // dwQuality
        write_u32(&mut file, 0)?; // dwSampleSize
        write_u16(&mut file, 0)?; // rcFrame.left
        write_u16(&mut file, 0)?; // rcFrame.top
        write_u16(&mut file, bw as u16)?; // rcFrame.right
        write_u16(&mut file, bh as u16)?; // rcFrame.bottom

        // --- strf (BITMAPINFOHEADER) ---
        write_fourcc(&mut file, FOURCC_STRF)?;
        write_u32(&mut file, 40)?; // chunk size
        write_u32(&mut file, 40)?; // biSize
        write_u32(&mut file, bw)?; // biWidth
        write_u32(&mut file, bh)?; // biHeight
        write_u16(&mut file, 1)?; // biPlanes
        write_u16(&mut file, 24)?; // biBitCount (MJPEG is reported as 24)
        write_fourcc(&mut file, FOURCC_MJPG)?; // biCompression
        write_u32(&mut file, 0)?; // biSizeImage
        write_u32(&mut file, 0)?; // biXPelsPerMeter
        write_u32(&mut file, 0)?; // biYPelsPerMeter
        write_u32(&mut file, 0)?; // biClrUsed
        write_u32(&mut file, 0)?; // biClrImportant

        // Patch LIST strl size: size field counts the fourcc + content.
        let strl_end = file.stream_position()?;
        let strl_size = (strl_end - strl_size_pos - 4) as u32;
        patch_u32(&mut file, strl_size_pos, strl_size)?;

        // Patch LIST hdrl size.
        let hdrl_end = file.stream_position()?;
        let hdrl_size = (hdrl_end - hdrl_size_pos - 4) as u32;
        patch_u32(&mut file, hdrl_size_pos, hdrl_size)?;

        // --- LIST movi ---
        write_fourcc(&mut file, FOURCC_LIST)?;
        let movi_list_size_pos = file.stream_position()?;
        write_u32(&mut file, 0)?; // patched in finish()
        write_fourcc(&mut file, FOURCC_MOVI)?;
        let movi_data_start = file.stream_position()?;

        Ok(AviWriter {
            file,
            width: bw,
            height: bh,
            fps,
            frame_count: 0,
            max_chunk_size: 0,
            movi_list_size_pos,
            movi_data_start,
            index: Vec::new(),
            finished: false,
        })
    }

    /// Append one JPEG frame as a `00db` chunk.
    pub fn write_frame_jpeg(&mut self, jpeg: &[u8]) -> io::Result<()> {
        if self.finished {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "AviWriter already finished",
            ));
        }
        if jpeg.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty JPEG frame"));
        }

        // Chunk payload must be word-aligned: pad odd lengths with one zero byte.
        let padded_len = if jpeg.len() % 2 == 1 { jpeg.len() + 1 } else { jpeg.len() };
        let chunk_size = padded_len as u32;

        // Offset of this chunk relative to movi data start (first chunk fourcc).
        let chunk_pos = self.file.stream_position()?;
        let rel_offset = (chunk_pos - self.movi_data_start) as u32;

        write_fourcc(&mut self.file, FOURCC_00DB)?;
        write_u32(&mut self.file, chunk_size)?;
        self.file.write_all(jpeg)?;
        if padded_len != jpeg.len() {
            self.file.write_all(&[0u8])?;
        }

        self.index.push(IndexEntry {
            offset: rel_offset,
            size: chunk_size,
        });
        self.frame_count += 1;
        if chunk_size > self.max_chunk_size {
            self.max_chunk_size = chunk_size;
        }
        Ok(())
    }

    /// Number of frames written so far.
    #[allow(dead_code)]
    pub fn frame_count(&self) -> u32 {
        self.frame_count
    }

    /// Update the frame rate written into the AVI headers during finish().
    pub fn set_fps(&mut self, fps: u32) {
        self.fps = fps.max(1);
    }

    /// Finalize the file: patch header fields, append `idx1`, and patch the
    /// RIFF and movi LIST sizes.
    pub fn finish(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;

        // Patch LIST movi size (counts 'movi' fourcc + all chunks).
        let movi_end = self.file.stream_position()?;
        let movi_size = (movi_end - self.movi_list_size_pos - 4) as u32;
        patch_u32(&mut self.file, self.movi_list_size_pos, movi_size)?;

        // Append idx1.
        write_fourcc(&mut self.file, FOURCC_IDX1)?;
        let idx_size = (self.index.len() * 16) as u32;
        write_u32(&mut self.file, idx_size)?;
        for e in &self.index {
            write_fourcc(&mut self.file, FOURCC_00DB)?;
            write_u32(&mut self.file, 0)?; // dwFlags (keyframe)
            write_u32(&mut self.file, e.offset)?;
            write_u32(&mut self.file, e.size)?;
        }

        // Patch RIFF size: total file size minus 8 (RIFF fourcc + size field).
        let file_end = self.file.stream_position()?;
        let riff_size = (file_end - 8) as u32;
        patch_u32(&mut self.file, 4, riff_size)?;

        // Patch avih fields.
        let microsec_per_frame = 1_000_000u32 / self.fps.max(1);
        let max_bytes_per_sec = (self.max_chunk_size as u64 * self.fps as u64) as u32;
        // avih starts right after LIST hdrl size field + 'hdrl' fourcc + 'avih' fourcc + chunk size.
        // We recorded positions implicitly; recompute by seeking to the known layout.
        // Layout offsets (from file start):
        //   0..4 RIFF, 4..8 size, 8..12 'AVI ', 12..16 LIST, 16..20 hdrl size,
        //   20..24 'hdrl', 24..28 'avih', 28..32 chunk size, 32..88 avih data.
        patch_u32(&mut self.file, 32, microsec_per_frame)?; // dwMicroSecPerFrame
        patch_u32(&mut self.file, 36, max_bytes_per_sec)?; // dwMaxBytesPerSec
        patch_u32(&mut self.file, 44, 0x10)?; // dwFlags: AVIF_HASINDEX
        patch_u32(&mut self.file, 48, self.frame_count)?; // dwTotalFrames
        patch_u32(&mut self.file, 60, self.max_chunk_size)?; // dwSuggestedBufferSize

        // Patch strh dwLength and dwSuggestedBufferSize.
        // LIST strl starts at 88: size field at 88..92, 'strl' at 92..96,
        // 'strh' at 96..100, chunk size at 100..104, strh data starts at 104.
        // dwLength is the 8th u32 in strh data (offset 104 + 7*4 = 132).
        patch_u32(&mut self.file, 132, self.fps)?; // dwRate
        patch_u32(&mut self.file, 140, self.frame_count)?; // dwLength
        patch_u32(&mut self.file, 144, self.max_chunk_size)?; // dwSuggestedBufferSize

        self.file.flush()?;
        Ok(())
    }

    /// Dimensions stored in the header (even-rounded).
    #[allow(dead_code)]
    pub fn stored_dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

fn even_up(v: u32) -> u32 {
    if v % 2 == 1 { v + 1 } else { v }
}

fn write_fourcc<W: Write>(w: &mut W, cc: &[u8; 4]) -> io::Result<()> {
    w.write_all(cc)
}

fn write_u32<W: Write>(w: &mut W, v: u32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn write_u16<W: Write>(w: &mut W, v: u16) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn patch_u32(file: &mut File, pos: u64, v: u32) -> io::Result<()> {
    let cur = file.stream_position()?;
    file.seek(SeekFrom::Start(pos))?;
    file.write_all(&v.to_le_bytes())?;
    file.seek(SeekFrom::Start(cur))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn read_u32(buf: &[u8], pos: usize) -> u32 {
        u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]])
    }

    fn read_fourcc(buf: &[u8], pos: usize) -> String {
        String::from_utf8_lossy(&buf[pos..pos + 4]).to_string()
    }

    #[test]
    fn avi_header_and_sizes_for_two_frames() {
        let tmp = std::env::temp_dir().join(format!(
            "reckit-avi-test-{}.avi",
            std::process::id()
        ));
        let frame1 = vec![0xFFu8, 0xD8, 0x01, 0x02, 0x03]; // odd length -> padded
        let frame2 = vec![0xFFu8, 0xD8, 0x04, 0x05, 0x06, 0x07]; // even length

        let mut w = AviWriter::new(&tmp, 640, 480, 25).expect("create avi");
        w.write_frame_jpeg(&frame1).expect("frame 1");
        w.write_frame_jpeg(&frame2).expect("frame 2");
        w.finish().expect("finish");

        let bytes = fs::read(&tmp).expect("read avi");
        assert_eq!(read_fourcc(&bytes, 0), "RIFF");
        assert_eq!(read_fourcc(&bytes, 8), "AVI ");
        assert_eq!(read_fourcc(&bytes, 12), "LIST");
        assert_eq!(read_fourcc(&bytes, 20), "hdrl");
        assert_eq!(read_fourcc(&bytes, 24), "avih");
        assert_eq!(read_fourcc(&bytes, 100), "strh");
        assert_eq!(read_fourcc(&bytes, 164), "strf");

        // RIFF size must equal file length minus 8.
        let riff_size = read_u32(&bytes, 4);
        assert_eq!(riff_size as usize, bytes.len() - 8);

        // LIST hdrl size must cover 'hdrl' + avih + strl.
        let hdrl_size = read_u32(&bytes, 16);
        assert!(hdrl_size > 0);

        // avih dwTotalFrames == 2, dwFlags has AVIF_HASINDEX bit.
        assert_eq!(read_u32(&bytes, 48), 2);
        assert_eq!(read_u32(&bytes, 44) & 0x10, 0x10);

        // strh dwLength == 2.
        assert_eq!(read_u32(&bytes, 140), 2);

        // movi LIST size must equal 'movi' + chunks.
        let movi_list_size_pos = 216; // LIST movi size field
        assert_eq!(read_fourcc(&bytes, 212), "LIST");
        assert_eq!(read_fourcc(&bytes, 220), "movi");
        let movi_size = read_u32(&bytes, movi_list_size_pos);
        // Chunk 1 padded to 6 bytes, chunk 2 is 6 bytes; each chunk has 8-byte header.
        assert_eq!(movi_size, 4 + 8 + 6 + 8 + 6);

        // idx1 present with 2 entries (32 bytes payload).
        let idx_pos = 216 + 4 + movi_size as usize;
        assert_eq!(read_fourcc(&bytes, idx_pos), "idx1");
        assert_eq!(read_u32(&bytes, idx_pos + 4), 32);
        assert_eq!(read_fourcc(&bytes, idx_pos + 8), "00db");
        assert_eq!(read_u32(&bytes, idx_pos + 12), 0); // flags
        assert_eq!(read_u32(&bytes, idx_pos + 16), 0); // first chunk offset rel movi
        assert_eq!(read_u32(&bytes, idx_pos + 20), 6); // padded size
        assert_eq!(read_fourcc(&bytes, idx_pos + 24), "00db");
        assert_eq!(read_u32(&bytes, idx_pos + 32), 14); // second chunk offset
        assert_eq!(read_u32(&bytes, idx_pos + 36), 6);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn odd_dimensions_are_even_rounded() {
        let tmp = std::env::temp_dir().join(format!(
            "reckit-avi-odd-{}.avi",
            std::process::id()
        ));
        let mut w = AviWriter::new(&tmp, 641, 481, 10).expect("create avi");
        assert_eq!(w.stored_dimensions(), (642, 482));
        w.write_frame_jpeg(&[0xFF, 0xD8, 0xAA]).expect("frame");
        w.finish().expect("finish");
        let bytes = fs::read(&tmp).expect("read avi");
        // avih dwWidth at offset 64, dwHeight at 68.
        assert_eq!(read_u32(&bytes, 64), 642);
        assert_eq!(read_u32(&bytes, 68), 482);
        let _ = fs::remove_file(&tmp);
    }
}
