// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Tests for Server::add_file, add_files, and add_files_with

use std::fs;
use std::path::PathBuf;

use builder::http_request::{HttpRequest, Method};
use builder::http_response::{HttpResponse, HttpResponseBuilder, Status};
use builder::ip_address::IpAddress;
use builder::server::Server;

fn addr() -> IpAddress {
    IpAddress::from([127, 0, 0, 1])
}

// A fresh directory for one test, so tests running in parallel don't share files
fn temp_dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("builder_static_file_{}_{}", std::process::id(), test));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn send(server: &Server, raw: &str) -> HttpResponse<'static> {
    let request = HttpRequest::new(raw).unwrap();
    server.invoke(&request, &addr()).into_owned()
}

fn get(server: &Server, path: &str) -> HttpResponse<'static> {
    send(server, &format!("GET {path} HTTP/1.1\r\nHost: example.com\r\n\r\n"))
}

#[test]
fn cached_text_files_have_their_content_type() {
    let dir = temp_dir("cached_text");
    let cases = [
        ("a.html", "<h1>hi</h1>", "text/html; charset=utf-8"),
        ("b.css", "body {}", "text/css; charset=utf-8"),
        ("c.js", "let x = 1;", "text/javascript; charset=utf-8"),
    ];
    let mut s = Server::new(());
    for (name, body, _) in cases {
        fs::write(dir.join(name), body).unwrap();
        assert!(s.add_file(&format!("/{name}"), dir.join(name), true));
    }
    for (name, body, content_type) in cases {
        let response = get(&s, &format!("/{name}"));
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.body(), body.as_bytes());
        assert_eq!(response.header("Content-Type"), Some(content_type));
        assert_eq!(response.header("X-Content-Type-Options"), Some("nosniff"));
    }
}

#[test]
fn cached_image_has_its_content_type() {
    let dir = temp_dir("cached_image");
    let bytes = [0x89, b'P', b'N', b'G', 0, 1, 2, 255];
    fs::write(dir.join("logo.png"), bytes).unwrap();
    let mut s = Server::new(());
    assert!(s.add_file("/logo.png", dir.join("logo.png"), true));
    let response = get(&s, "/logo.png");
    assert_eq!(response.status_code(), 200);
    assert_eq!(response.body(), bytes);
    assert_eq!(response.header("Content-Type"), Some("image/png"));
}

#[test]
fn accept_header_is_ignored() {
    let dir = temp_dir("accept");
    fs::write(dir.join("index.html"), "<p>page</p>").unwrap();
    let mut s = Server::new(());
    assert!(s.add_file("/index.html", dir.join("index.html"), true));
    let response = send(&s, "GET /index.html HTTP/1.1\r\nHost: example.com\r\nAccept: image/png\r\n\r\n");
    assert_eq!(response.status_code(), 200);
    assert_eq!(response.header("Content-Type"), Some("text/html; charset=utf-8"));
    assert_eq!(response.body(), b"<p>page</p>");
}

#[test]
fn cached_file_keeps_the_content_it_was_added_with() {
    let dir = temp_dir("cached_edit");
    let file = dir.join("a.txt");
    fs::write(&file, "before").unwrap();
    let mut s = Server::new(());
    assert!(s.add_file("/a.txt", &file, true));
    fs::write(&file, "after").unwrap();
    assert_eq!(get(&s, "/a.txt").body(), b"before");
}

#[test]
fn uncached_file_is_read_on_every_request() {
    let dir = temp_dir("uncached_edit");
    let file = dir.join("a.txt");
    fs::write(&file, "before").unwrap();
    let mut s = Server::new(());
    assert!(s.add_file("/a.txt", &file, false));
    assert_eq!(get(&s, "/a.txt").body(), b"before");
    fs::write(&file, "after").unwrap();
    assert_eq!(get(&s, "/a.txt").body(), b"after");
}

#[test]
fn uncached_file_can_be_added_before_it_exists() {
    let dir = temp_dir("uncached_later");
    let file = dir.join("later.css");
    let mut s = Server::new(());
    assert!(s.add_file("/later.css", &file, false));
    assert_eq!(get(&s, "/later.css").status_code(), 404);
    fs::write(&file, "p {}").unwrap();
    assert_eq!(get(&s, "/later.css").status_code(), 200);
}

#[test]
fn uncached_file_deleted_after_adding_is_not_found() {
    let dir = temp_dir("uncached_deleted");
    let file = dir.join("gone.js");
    fs::write(&file, "1").unwrap();
    let mut s = Server::new(());
    assert!(s.add_file("/gone.js", &file, false));
    fs::remove_file(&file).unwrap();
    assert_eq!(get(&s, "/gone.js").status_code(), 404);
}

#[test]
fn head_has_content_length_without_body() {
    let dir = temp_dir("head");
    fs::write(dir.join("a.css"), "body { color: red; }").unwrap();
    fs::write(dir.join("b.css"), "p {}").unwrap();
    let mut s = Server::new(());
    assert!(s.add_file("/a.css", dir.join("a.css"), true));
    assert!(s.add_file("/b.css", dir.join("b.css"), false));
    for (path, len) in [("/a.css", "20"), ("/b.css", "4")] {
        let response = send(&s, &format!("HEAD {path} HTTP/1.1\r\nHost: example.com\r\n\r\n"));
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.header("Content-Length"), Some(len));
        assert!(response.body().is_empty());
    }
}

#[test]
fn other_methods_are_not_allowed() {
    let dir = temp_dir("post");
    fs::write(dir.join("a.txt"), "x").unwrap();
    let mut s = Server::new(());
    assert!(s.add_file("/a.txt", dir.join("a.txt"), true));
    let response = send(&s, "POST /a.txt HTTP/1.1\r\nHost: example.com\r\nContent-Length: 0\r\n\r\n");
    assert_eq!(response.status_code(), 405);
    assert_eq!(response.header("Allow"), Some("GET, HEAD"));
}

#[test]
fn unsupported_extension_is_rejected() {
    let dir = temp_dir("unsupported");
    fs::write(dir.join("a.exe"), "x").unwrap();
    fs::write(dir.join("noext"), "x").unwrap();
    let mut s = Server::new(());
    assert!(!s.add_file("/a.exe", dir.join("a.exe"), true));
    assert!(!s.add_file("/a.exe", dir.join("a.exe"), false));
    assert!(!s.add_file("/noext", dir.join("noext"), true));
    assert_eq!(get(&s, "/a.exe").status_code(), 404);
}

#[test]
fn missing_cached_file_is_rejected() {
    let dir = temp_dir("missing_cached");
    let mut s = Server::new(());
    assert!(!s.add_file("/nope.html", dir.join("nope.html"), true));
}

#[test]
fn file_on_a_taken_route_is_rejected() {
    let dir = temp_dir("taken");
    fs::write(dir.join("a.txt"), "file").unwrap();
    let mut s = Server::new(());
    s.add_endpoint(Method::Get, "/a.txt", |_request: &HttpRequest, _state: &()| -> HttpResponse {
        HttpResponseBuilder::from_text(Status::Ok, "handler").build()
    });
    assert!(!s.add_file("/a.txt", dir.join("a.txt"), true));
    assert_eq!(get(&s, "/a.txt").body(), b"handler");
}

#[test]
fn add_files_serves_each_file_at_its_path() {
    // add_files uses the paths as given, so they are relative to the working directory
    // The directory is written with "/" (not built with PathBuf::join), so the same string works
    // as a file path on every OS and as part of the uri a client requests
    let dir = format!("target/builder_add_files_{}", std::process::id());
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(format!("{dir}/sub")).unwrap();
    fs::write(format!("{dir}/a.css"), "a").unwrap();
    fs::write(format!("{dir}/sub/b.js"), "b").unwrap();

    let a = format!("{dir}/a.css");
    let b = format!("./{dir}/sub/b.js");
    let mut s = Server::new(());
    assert!(s.add_files([&a, &b]));
    assert_eq!(get(&s, &format!("/{a}")).body(), b"a");
    assert_eq!(get(&s, &format!("/{dir}/sub/b.js")).body(), b"b");

    // One bad file doesn't stop the others, but the result says something failed
    let c = format!("{dir}/c.css");
    fs::write(&c, "c").unwrap();
    assert!(!s.add_files_with([format!("{dir}/missing.exe"), c.clone()], false));
    assert_eq!(get(&s, &format!("/{c}")).body(), b"c");

    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(windows)]
#[test]
fn add_files_turns_backslashes_into_slashes() {
    // A Windows path with backslashes is still served at a uri with forward slashes
    let dir = format!("target/builder_add_files_backslash_{}", std::process::id());
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(format!("{dir}/sub")).unwrap();
    fs::write(format!("{dir}/sub/a.css"), "a").unwrap();

    let windows_path = format!("{dir}/sub/a.css").replace('/', "\\");
    let mut s = Server::new(());
    assert!(s.add_files([format!(".\\{windows_path}")]));
    assert_eq!(get(&s, &format!("/{dir}/sub/a.css")).body(), b"a");

    fs::remove_dir_all(&dir).unwrap();
}
