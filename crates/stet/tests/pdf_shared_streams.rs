// stet - A PostScript Interpreter
// Copyright (c) 2026 Scott Bowman
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! PDF output writes an image that is drawn on several pages once.
//!
//! Each use was a stream of its own, so a logo on every page of a document
//! was in the file as often as the document has pages.
#![cfg(feature = "pdf-output")]

use stet::Interpreter;
use stet_pdf_reader::PdfDocument;

/// A page with a 2×2 gray image of `samples`, in hexadecimal.
fn page(samples: &str) -> String {
    format!(
        "gsave 100 100 scale /DeviceGray setcolorspace\n\
         << /ImageType 1 /Width 2 /Height 2 /BitsPerComponent 8 /Decode [0 1]\n\
            /ImageMatrix [2 0 0 2 0 0] /DataSource <{samples}> >> image\n\
         grestore showpage\n"
    )
}

#[test]
fn an_image_on_several_pages_is_written_once() {
    let job = format!(
        "%!PS\n{0}{1}{0}{0}",
        page("00408020"),
        page("FF408020") // another image, between two uses of the first
    );
    let pdf = Interpreter::new()
        .render_to_pdf(job.as_bytes(), 72.0)
        .unwrap();

    let key = b"/Subtype /Image";
    let images = pdf.windows(key.len()).filter(|w| w == key).count();
    assert_eq!(images, 2);

    // Every page still draws its own.
    let doc = PdfDocument::from_bytes(&pdf).unwrap();
    let pages: Vec<Vec<u8>> = (0..4)
        .map(|page| doc.render_page_to_rgba(page, 72.0).unwrap().0)
        .collect();
    assert_eq!(pages[0], pages[2]);
    assert_eq!(pages[0], pages[3]);
    assert_ne!(pages[0], pages[1]);
}
