//! Downloading a release's bundle by ranges (docs/apps-and-backends.md,
//! "Cheap checks"): a zip compresses each entry by itself and lists them
//! at its end, so an update fetches the file's start (for its length and
//! the manifest) and that list with a `Range` request each, then only the
//! entries it needs, into a sparse local copy that
//! [`Bundle`](crate::bundle::Bundle) opens as usual. Every entry is still
//! checked against the manifest's hash when it is extracted, so a wrong
//! range costs a failed update, never a wrong file.
//!
//! It falls back to the whole file when the server answers a range with
//! `200`, or with other bytes than asked; for a zip it can't read the end
//! of (zip64, bytes before the first entry); and when the entries needed
//! are most of the file. A first install gets the whole file directly.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use hyper::header;
use kith_proto::MANIFEST_FILE;
use tracing::debug;
use url::Url;

use crate::bundle;
use crate::signed::{
    FetchError, MAX_BUNDLE_LEN, SignedAppError, blocking, header_value, read_body, send,
};

/// The start of the file fetched first: its length, and the manifest.
const HEAD: u64 = 64 << 10;

/// The end of the file fetched next: the end record, its comment (at most
/// 64 KiB) and, for most apps, the whole central directory.
const TAIL: u64 = 64 << 10;

/// Entries closer than this are fetched in one range.
const MAX_GAP: u64 = 32 << 10;

/// Most range requests for one download, after the start's and the end's.
const MAX_RANGES: usize = 32;

/// Downloads the bundle at `url` (named `name` in errors) to `out`. With
/// `wanted` (entry names), only the bundle's manifest and those entries,
/// if the server answers ranges; otherwise the whole file.
pub(crate) async fn download(
    http: &reqwest::Client,
    url: &Url,
    name: &str,
    wanted: Option<Vec<String>>,
    out: &Path,
) -> Result<(), SignedAppError> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(out)?;
    if let Some(wanted) = wanted {
        match ranges(http, url, wanted, out, &mut file).await {
            Ok(Got::Done) => return Ok(()),
            Ok(Got::Whole(reason)) => debug!(%url, reason, "fetching the whole bundle"),
            // A range answered otherwise than asked, or the file replaced
            // meanwhile (the whole one is then checked as usual).
            Err(FetchError::Fetch { error, .. }) => {
                debug!(%url, error, "ranges failed, fetching the whole bundle");
            }
            Err(e) => return Err(e.for_path(name)),
        }
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
    }
    let response = send(http, url, Vec::new())
        .await
        .map_err(|e| e.for_path(name))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(FetchError::status(url, &response).for_path(name));
    }
    read_body(url, response, MAX_BUNDLE_LEN, |chunk| file.write_all(chunk))
        .await
        .map_err(|e| e.for_path(name))?;
    file.sync_all()?;
    Ok(())
}

enum Got {
    /// The parts needed are in the file.
    Done,
    /// Fetch the whole file instead, for this reason.
    Whole(&'static str),
}

async fn ranges(
    http: &reqwest::Client,
    url: &Url,
    wanted: Vec<String>,
    out: &Path,
    file: &mut fs::File,
) -> Result<Got, FetchError> {
    // The start of the file: its length, and the manifest, which `kith
    // bundle` writes first. A server without ranges answers with all of
    // it, which is as good. (Not a suffix range for the end first: GitHub's
    // release files answer those with a 501.)
    let asked = format!("bytes=0-{}", HEAD - 1);
    let response = send(http, url, vec![(header::RANGE, asked)]).await?;
    match response.status() {
        reqwest::StatusCode::OK => {
            read_body(url, response, MAX_BUNDLE_LEN, |chunk| file.write_all(chunk)).await?;
            file.sync_all().map_err(FetchError::Io)?;
            return Ok(Got::Done);
        }
        reqwest::StatusCode::PARTIAL_CONTENT => {}
        _ => return Err(FetchError::status(url, &response)),
    }
    let Some((0, total)) = content_range(&response) else {
        return Ok(Got::Whole("no usable Content-Range"));
    };
    if total > MAX_BUNDLE_LEN {
        return Err(FetchError::TooLarge);
    }
    // Later ranges go where the redirects led (a release's file, not
    // "latest"), and must be of the same file.
    let same = Same {
        at: response.url().clone(),
        etag: header_value(&response, header::ETAG),
        total,
    };
    file.set_len(total).map_err(FetchError::Io)?;
    let head = HEAD.min(total);
    let mut fetched = read_range(url, response, 0..head, file).await?;

    // The end: the end record and, for most apps, the whole list of
    // entries.
    let end = total.saturating_sub(TAIL);
    if end.max(head) < total {
        fetched += fetch_range(http, end.max(head)..total, &same, file).await?;
    }
    let mut tail = vec![0; (total - end) as usize];
    file.seek(SeekFrom::Start(end))
        .and_then(|_| file.read_exact(&mut tail))
        .map_err(FetchError::Io)?;
    let Some(list) = bundle::central_directory_start(&tail, end) else {
        return Ok(Got::Whole("not a zip whose end it can read"));
    };
    if list.max(head) < end {
        fetched += fetch_range(http, list.max(head)..end, &same, file).await?;
    }

    let path = out.to_owned();
    let spans = blocking(move || {
        let mut names: Vec<&str> = wanted.iter().map(String::as_str).collect();
        names.push(MANIFEST_FILE);
        bundle::entry_spans(&path, &names)
    })
    .await;
    let spans = match spans {
        Ok(spans) => spans,
        // Not a zip after all, or a broken one: the whole file says which.
        Err(_) => return Ok(Got::Whole("no readable list of entries")),
    };
    // Less what the start and the end had.
    let spans: Vec<_> = spans
        .into_iter()
        .map(|r| r.start.max(head)..r.end.min(list))
        .filter(|r| r.start < r.end)
        .collect();
    let spans = merge(spans, MAX_GAP, MAX_RANGES);
    let needed: u64 = spans.iter().map(|r| r.end - r.start).sum();
    if fetched + needed > total / 2 && !spans.is_empty() {
        return Ok(Got::Whole("most of the file is needed"));
    }
    debug!(%url, ranges = spans.len(), needed, total, "fetching the bundle's new entries");
    for span in spans {
        fetch_range(http, span, &same, file).await?;
    }
    file.sync_all().map_err(FetchError::Io)?;
    Ok(Got::Done)
}

/// Where later ranges are fetched from, and what every answer must agree
/// on with the first.
struct Same {
    at: Url,
    etag: Option<String>,
    total: u64,
}

/// Fetches `range` of the file into the same place in `file`; returns its
/// length.
async fn fetch_range(
    http: &reqwest::Client,
    range: Range<u64>,
    same: &Same,
    file: &mut fs::File,
) -> Result<u64, FetchError> {
    let url = &same.at;
    let asked = format!("bytes={}-{}", range.start, range.end - 1);
    let response = send(http, url, vec![(header::RANGE, asked)]).await?;
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(FetchError::status(url, &response));
    }
    let etag = header_value(&response, header::ETAG);
    if content_range(&response) != Some((range.start, same.total))
        || (etag.is_some() && same.etag.is_some() && etag != same.etag)
    {
        return Err(changed(url));
    }
    read_range(url, response, range, file).await
}

/// Writes `response`, the bytes `range` of the file, into the same place
/// in `file`; returns its length.
async fn read_range(
    url: &Url,
    response: reqwest::Response,
    range: Range<u64>,
    file: &mut fs::File,
) -> Result<u64, FetchError> {
    file.seek(SeekFrom::Start(range.start))
        .map_err(FetchError::Io)?;
    let mut len = 0u64;
    read_body(url, response, range.end - range.start, |chunk| {
        len += chunk.len() as u64;
        file.write_all(chunk)
    })
    .await?;
    if len != range.end - range.start {
        return Err(changed(url));
    }
    Ok(len)
}

fn changed(url: &Url) -> FetchError {
    FetchError::Fetch {
        url: url.to_string(),
        error: "the file changed while it was downloaded".into(),
    }
}

/// A `206`'s first byte and the file's length, from `Content-Range: bytes
/// <first>-<last>/<length>`.
fn content_range(response: &reqwest::Response) -> Option<(u64, u64)> {
    parse_content_range(&header_value(response, header::CONTENT_RANGE)?)
}

fn parse_content_range(value: &str) -> Option<(u64, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let (first, last, total) = (
        first.parse().ok()?,
        last.parse::<u64>().ok()?,
        total.parse().ok()?,
    );
    (first <= last && last < total).then_some((first, total))
}

/// `spans` in order, joined where they are at most `gap` apart; then, while
/// more than `max` are left, across the smallest gaps.
fn merge(mut spans: Vec<Range<u64>>, gap: u64, max: usize) -> Vec<Range<u64>> {
    spans.sort_unstable_by_key(|r| r.start);
    let mut merged: Vec<Range<u64>> = Vec::new();
    for span in spans {
        match merged.last_mut() {
            Some(last) if span.start <= last.end.saturating_add(gap) => {
                last.end = last.end.max(span.end);
            }
            _ => merged.push(span),
        }
    }
    if merged.len() <= max {
        return merged;
    }
    let mut gaps: Vec<u64> = merged.windows(2).map(|w| w[1].start - w[0].end).collect();
    gaps.sort_unstable();
    // Joining every gap up to this one leaves at most `max`.
    let widest = gaps[merged.len() - max.max(1) - 1];
    merge(merged, widest, usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_ranges() {
        assert_eq!(parse_content_range("bytes 0-99/1000"), Some((0, 1000)));
        assert_eq!(parse_content_range("bytes 900-999/1000"), Some((900, 1000)));
        assert_eq!(parse_content_range("bytes 0-99/*"), None);
        assert_eq!(parse_content_range("bytes 0-1000/1000"), None);
        assert_eq!(parse_content_range("bytes */1000"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }

    #[test]
    fn merges() {
        assert_eq!(merge(vec![], 10, 4), vec![]);
        // Touching, near, overlapping, far; out of order.
        assert_eq!(
            merge(vec![50..60, 0..10, 10..20, 25..30, 200..210, 55..70], 5, 4),
            vec![0..30, 50..70, 200..210]
        );
        // Too many: the smallest gaps are joined first.
        assert_eq!(
            merge(vec![0..1, 100..101, 102..103, 1000..1001, 1010..1011], 0, 2),
            vec![0..103, 1000..1011]
        );
        assert_eq!(merge(vec![0..1, 5..6, 10..11], 0, 1), vec![0..11]);
    }
}
