use putio_sdk::{
    AccessToken, Account, Client, ErrorKind, FileId, Request, Response, Result, Transport,
};
use std::io::{self, Write};
use std::task::{Context, Poll, Waker};

fn account() -> Account {
    struct Fixture;
    impl Transport for Fixture {
        async fn send(&mut self, request: Request) -> io::Result<Response> {
            assert_eq!(
                request.url,
                "https://api.put.io/v2/account/info?download_token=1"
            );
            Ok(Response {
                status: 200,
                headers: vec![],
                body: br#"{"status":"OK","info":{"user_id":7,"download_token":"fixture-media"}}"#
                    .to_vec(),
            })
        }
    }
    let mut client = Client::new(
        Fixture,
        Some(AccessToken::new("fixture-api".into()).unwrap()),
    );
    let mut future = std::pin::pin!(client.account());
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(result) => result.unwrap(),
        Poll::Pending => panic!("fixture must reply immediately"),
    }
}

fn head(status: u16, headers: &[(&str, &str)]) -> Response {
    Response {
        status,
        headers: headers.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
        body: vec![],
    }
}

fn receive(
    offset: u64,
    size: u64,
    response: Response,
    chunks: &[&[u8]],
    sink: &mut Vec<u8>,
) -> Result<()> {
    let request = account().download(FileId::new(2), offset)?;
    assert_eq!(request.method, "GET");
    let ranges: Vec<_> = request
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("range"))
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(ranges, [format!("bytes={offset}-")]);
    let mut body = response.download_body(offset, size)?;
    for chunk in chunks {
        sink.write_all(body.chunk(chunk)?).unwrap();
    }
    body.finish()
}

const RANGE: (&str, &str) = ("Content-Range", "bytes 3-7/8");
const LENGTH: (&str, &str) = ("Content-Length", "5");

#[test]
fn streams_from_zero_and_appends_only_the_requested_suffix() {
    let mut sink = vec![];
    let tiny = head(206, &[("content-range", "bytes 0-0/1")]);
    receive(0, 1, tiny, &[b"x"], &mut sink).unwrap();
    assert_eq!(sink, b"x");

    let mut sink = b"abc".to_vec();
    let response = head(
        206,
        &[
            ("CONTENT-range", "\tBytes 3-7/8 "),
            ("content-LENGTH", " 5\t"),
            ("Content-Encoding", "Identity"),
        ],
    );
    receive(3, 8, response, &[b"de", b"", b"fgh"], &mut sink).unwrap();
    assert_eq!(sink, b"abcdefgh");
}

#[test]
fn counts_more_than_four_gib_with_one_reused_buffer() {
    let response = head(
        206,
        &[
            ("Content-Range", "bytes 0-4294967296/4294967297"),
            ("Transfer-Encoding", "chunked"),
        ],
    );
    let mut body = response.download_body(0, 4_294_967_297).unwrap();
    let block = [42; 65536];
    let mut sink = io::sink();
    for _ in 0..65536 {
        sink.write_all(body.chunk(&block).unwrap()).unwrap();
    }
    sink.write_all(body.chunk(b"!").unwrap()).unwrap();
    body.finish().unwrap();

    let last = head(
        206,
        &[(
            "Content-Range",
            "bytes 18446744073709551614-18446744073709551614/18446744073709551615",
        )],
    );
    let mut suffix = vec![];
    receive(u64::MAX - 1, u64::MAX, last, &[b"!"], &mut suffix).unwrap();
    assert_eq!(suffix, b"!");
}

#[test]
fn rejects_impossible_offsets_before_examining_the_response() {
    for (offset, size) in [(1, 0), (8, 8), (9, 8), (u64::MAX, u64::MAX)] {
        assert_eq!(
            head(416, &[]).download_body(offset, size).unwrap_err().kind,
            ErrorKind::Validation
        );
    }
}

#[test]
fn rejects_ignored_ranges_wrong_status_and_buffered_bodies_before_writing() {
    let mut buffered = head(206, &[RANGE, LENGTH]);
    buffered.body = b"defgh".to_vec();
    for (offset, response) in [
        (0, head(200, &[("Content-Length", "8")])),
        (3, head(200, &[("Content-Length", "8")])),
        (3, head(200, &[RANGE, LENGTH])),
        (3, head(204, &[RANGE])),
        (3, head(302, &[RANGE])),
        (3, head(416, &[("Content-Range", "bytes */8")])),
        (3, head(500, &[RANGE])),
        (3, head(206, &[LENGTH])),
        (3, buffered),
    ] {
        let mut sink = b"abc".to_vec();
        let error = receive(offset, 8, response, &[b"defgh"], &mut sink).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Contract);
        assert_eq!(sink, b"abc");
    }
}

#[test]
fn requires_the_exact_single_range_and_known_total() {
    for value in [
        "bytes 0-7/8",
        "bytes 4-7/8",
        "bytes 3-6/8",
        "bytes 3-8/8",
        "bytes 3-7/9",
        "bytes 3-7/*",
        "bytes */8",
        "items 3-7/8",
        "bytes +3-7/8",
        "bytes 3-+7/8",
        "bytes 3-7/+8",
        "bytes 3-7/18446744073709551616",
        "bytes  3-7/8",
        "bytes 3-7/8\r\n",
        "bytes 3-7/8, bytes 3-7/8",
    ] {
        let response = head(206, &[("Content-Range", value)]);
        assert_eq!(
            response.download_body(3, 8).unwrap_err().kind,
            ErrorKind::Contract,
            "{value:?}"
        );
    }
}

#[test]
fn rejects_ambiguous_lengths_ranges_and_encodings() {
    let identity = ("Content-Encoding", "identity");
    let chunked = ("Transfer-Encoding", "chunked");
    for headers in [
        vec![RANGE, ("content-range", RANGE.1)],
        vec![RANGE, ("Content-Type", "Multipart/ByteRanges; boundary=x")],
        vec![RANGE, LENGTH, ("content-length", "5")],
        vec![RANGE, ("Content-Length", "5, 5")],
        vec![RANGE, ("Content-Length", "+5")],
        vec![RANGE, ("Content-Length", "")],
        vec![RANGE, ("Content-Length", "18446744073709551616")],
        vec![RANGE, ("Content-Length", "4")],
        vec![RANGE, ("Content-Length", "8")],
        vec![RANGE, identity, ("content-encoding", "identity")],
        vec![RANGE, ("Content-Encoding", "gzip")],
        vec![RANGE, ("Content-Encoding", "identity, br")],
        vec![RANGE, ("Content-Encoding", "")],
        vec![RANGE, LENGTH, chunked],
        vec![RANGE, chunked, chunked],
        vec![RANGE, ("Transfer-Encoding", "gzip, chunked")],
    ] {
        assert_eq!(
            head(206, &headers).download_body(3, 8).unwrap_err().kind,
            ErrorKind::Contract,
            "{headers:?}"
        );
    }
}

#[test]
fn short_eof_and_overruns_never_complete_or_write_the_offending_chunk() {
    for (chunks, expected) in [
        (vec![], &b"abc"[..]),
        (vec![&b"defg"[..]], b"abcdefg"),
        (vec![b"defghi"], b"abc"),
        (vec![b"de", b"fghi"], b"abcde"),
        (vec![b"defgh", b"i"], b"abcdefgh"),
    ] {
        let mut sink = b"abc".to_vec();
        let error = receive(3, 8, head(206, &[RANGE]), &chunks, &mut sink).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Contract);
        assert_eq!(sink, expected);
    }

    let mut body = head(206, &[RANGE, LENGTH]).download_body(3, 8).unwrap();
    assert!(body.chunk(b"defghi").is_err());
    assert!(body.chunk(b"defgh").is_err());
    assert!(body.finish().is_err());
}

#[test]
fn empty_file_requires_explicit_zero_length_and_clean_eof() {
    let zero = ("Content-Length", "0");
    let mut sink = vec![];
    receive(0, 0, head(200, &[zero]), &[], &mut sink).unwrap();
    let mut body = head(200, &[zero]).download_body(0, 0).unwrap();
    assert!(body.chunk(b"x").is_err());
    assert!(body.finish().is_err());
    for response in [
        head(200, &[]),
        head(200, &[zero, zero]),
        head(200, &[("Content-Length", "1")]),
        head(200, &[zero, ("Content-Range", "bytes */0")]),
        head(200, &[zero, ("Content-Encoding", "gzip")]),
        head(204, &[zero]),
        head(206, &[zero, ("Content-Range", "bytes 0-0/0")]),
        head(416, &[zero, ("Content-Range", "bytes */0")]),
    ] {
        assert_eq!(
            response.download_body(0, 0).unwrap_err().kind,
            ErrorKind::Contract
        );
    }
    assert!(sink.is_empty());
}
