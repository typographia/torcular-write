//! Shared content-stream splicing primitives (ARCH-TODO A7).
//!
//! Translation write-back and redaction both need to add a stream to a page's
//! `/Contents`; keeping one implementation here stops the two features from
//! drifting.  The text-span removal itself lives in [`crate::translate`] and
//! [`crate::select`], which redaction reuses rather than copying.

use torcular_syntax::lopdf::{dictionary, ObjectId, Stream};
use torcular_syntax::{Document, Object};

use crate::WriteError;

/// Appends a new content stream after every existing stream of a page.
pub fn append_content_stream(
    document: &mut Document,
    page_id: ObjectId,
    content: &[u8],
) -> Result<ObjectId, WriteError> {
    let stream_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
    let page = document
        .get_dictionary_mut(page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let existing = page.get(b"Contents").ok().cloned();
    let contents = match existing {
        Some(Object::Array(mut array)) => {
            array.push(Object::Reference(stream_id));
            Object::Array(array)
        }
        Some(single) => Object::Array(vec![single, Object::Reference(stream_id)]),
        None => Object::Reference(stream_id),
    };
    page.set("Contents", contents);
    Ok(stream_id)
}
