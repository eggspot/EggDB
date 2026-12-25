//! EggDB's content extraction for full-text search (D56): [`inflate`] decompresses DEFLATE
//! (RFC 1951), [`gunzip`] gzip (RFC 1952) and [`zlib_inflate`] the zlib format (RFC 1950) that
//! HTTP's `deflate` coding names (D343), [`ZipArchive`] reads ZIP archives (PKWARE's APPNOTE, stored and deflated
//! entries, CRC-checked), and [`extract_text`] returns the text of Office Open XML (ECMA-376:
//! `.docx`, `.xlsx`, `.pptx`), OpenDocument (OASIS ODF: `.odt`, `.ods`, `.odp`) and PDF files, [`read_sheet`]
//! and [`write_sheet`] read and write an `.xlsx` worksheet as rows of cells (D506), and
//! [`write_stored`] writes a ZIP archive of uncompressed entries, and [`deflate`], [`zlib_deflate`] and [`gzip`] compress. Every
//! reader bounds what it produces, so a hostile file cannot exhaust memory.

mod deflate;
mod image;
mod inflate;
mod pdf;
mod sheet;
mod text;
mod zip;

pub use deflate::{deflate, gzip, zlib_deflate};
pub use image::{
    Crop, Fit, Image, RenditionFormat, Transform, crop, decode_image, encode_image, fit, rendition,
    source_format, transform, transformed,
};
pub use inflate::{
    DecompressError, gunzip, gunzip_within_memory, inflate, zlib_inflate,
    zlib_inflate_within_memory,
};
pub use sheet::{SheetCell, read_sheet, write_sheet};
pub use zip::{ZipArchive, ZipEntry, crc32, write_stored};

/// Why content could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentError(pub String);

impl std::fmt::Display for ContentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The text of an Office Open XML or OpenDocument file, one paragraph per line, or of a PDF
/// file, one line per drawn text line, decompressing at most `limit` bytes per part and
/// refusing a text longer than `limit`.
pub fn extract_text(file: &[u8], limit: usize) -> Result<String, ContentError> {
    if file.starts_with(b"%PDF-") {
        return pdf::text(file, limit);
    }
    text::extract(&ZipArchive::new(file)?, limit)
}

#[cfg(test)]
mod tests;
