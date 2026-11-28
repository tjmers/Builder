// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::http_request::{to_text, HttpRequest, Method, ParseError};
use crate::http_response::{HttpResponse, HttpResponseBuilder, Reply, Status, VERSIONS_SUPPORTED};
use crate::image::{Image, ImageType};
use crate::ip_address::IpAddress;
use crate::tcp_listener::TcpListener;
use crate::text::{TextFile, TextType};

// The response may borrow from the state, so a handler can return a response cached there without copying it
pub type RequestHandler<S> = for <'r, 'a, 's> fn(&'r HttpRequest<'a>, &'s S) -> HttpResponse<'s>;

// A file served by Server::add_file
enum StaticFile {
    // Built once when it was added, and sent from memory without copying
    Cached(HttpResponse<'static>),
    // Read from disk and built on every request, so large files do not stay in memory
    OnDisk(PathBuf),
}

// What answers one method on one path
enum Route<S> {
    Handler(RequestHandler<S>),
    File(StaticFile),
}

struct UriLookupTable<S> {
    handlers: [Option<Route<S>>; Method::COUNT],
    next: HashMap<String, UriLookupTable<S>>,
}

impl<S> Default for UriLookupTable<S> {
    fn default() -> Self {
        Self {
            handlers: std::array::from_fn(|_| None),
            next: HashMap::new(),
        }
    }
}

// Whether a file's extension is one that can be served, checked without reading the file
fn is_servable(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| TextType::try_from(ext).is_ok() || ImageType::try_from(ext).is_ok())
}

// Reads a file and builds the 200 response for it, with the Content-Type from its extension
// The Accept header is not checked, as Apache and nginx don't for static files (RFC 9110 12.5.1 allows it)
fn load_file_response(path: &Path) -> io::Result<HttpResponse<'static>> {
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    let mut response: HttpResponseBuilder = if TextType::try_from(ext).is_ok() {
        Reply::new(Status::Ok, TextFile::load(path)?).into()
    } else {
        Reply::new(Status::Ok, Image::load(path)?).into()
    };
    // Browsers must use the Content-Type sent, not guess one from the bytes,
    // so a mislabeled file can never be run as HTML or script
    response.headers_mut().insert("X-Content-Type-Options".to_owned(), "nosniff".to_owned());
    Ok(response.build())
}

// The uri a file is served at by add_files: "/" + its path, with forward slashes
// "src/style.css" and "./src/style.css" both become "/src/style.css"
fn file_uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut rest = path.as_str();
    loop {
        if let Some(after) = rest.strip_prefix("./") {
            rest = after;
        } else if let Some(after) = rest.strip_prefix('/') {
            rest = after;
        } else {
            break;
        }
    }
    format!("/{rest}")
}

// The segments of a path between its slashes, one per level of the lookup table
// A slash that ends the path stays on the last segment, so "/about/" is a different path from "/about"
fn segments(path: &str) -> impl Iterator<Item = &str> {
    let mut rest = path.strip_prefix('/').unwrap_or(path);
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (segment, after) = match rest.find('/') {
            Some(slash) if slash != rest.len() - 1 => (&rest[..slash], &rest[slash + 1..]),
            _ => (rest, ""),
        };
        rest = after;
        Some(segment)
    })
}

// Comma separated names of the methods with handlers, for the Allow header
fn allowed_methods<S>(handlers: &[Option<Route<S>>; Method::COUNT]) -> String {
    let has = |method: Method| handlers[method as usize].is_some();
    Method::ALL
        .into_iter()
        .filter(|&method| has(method) || (method == Method::Head && has(Method::Get)))
        .map(Method::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

pub struct Server<S = ()> {
    root_lookup: UriLookupTable<S>,
    state: S,
}



impl<S> Server<S> {
    pub fn new(state: S) -> Self {
        Self {
            root_lookup: UriLookupTable::default(),
            state,
        }
    }

    pub fn add_endpoint(
        &mut self,
        method: Method,
        uri: &str,
        callback: RequestHandler<S>
    ) -> bool {
        self.insert(method, uri, Route::Handler(callback))
    }

    // Serves the file at path for GET (and HEAD) requests to uri, with the Content-Type from its extension
    // cache = true reads the file now and keeps it in memory; false reads it again on every request,
    // so large files do not use memory and edits show up without a restart
    // Fails if the extension can't be served, or if a cached file can't be read
    pub fn add_file(&mut self, uri: &str, path: impl AsRef<Path>, cache: bool) -> bool {
        let path = path.as_ref();
        if !is_servable(path) {
            log_error!("Cannot serve {}: unsupported file type", path.display());
            return false;
        }
        let file = if cache {
            match load_file_response(path) {
                Ok(response) => StaticFile::Cached(response),
                Err(e) => {
                    log_error!("Cannot serve {}: {}", path.display(), e);
                    return false;
                }
            }
        } else {
            StaticFile::OnDisk(path.to_owned())
        };
        self.insert(Method::Get, uri, Route::File(file))
    }

    // Serves each file at "/" + its path ("src/style.css" is GET /src/style.css), cached in memory
    // Every file is added even if one fails, and the result is false if any failed
    pub fn add_files<P: AsRef<Path>>(&mut self, paths: impl IntoIterator<Item = P>) -> bool {
        self.add_files_with(paths, true)
    }

    // add_files, choosing whether the files are cached in memory or read on every request (see add_file)
    pub fn add_files_with<P: AsRef<Path>>(&mut self, paths: impl IntoIterator<Item = P>, cache: bool) -> bool {
        let mut all_added = true;
        for path in paths {
            let path = path.as_ref();
            all_added &= self.add_file(&file_uri(path), path, cache);
        }
        all_added
    }

    fn insert(&mut self, method: Method, uri: &str, route: Route<S>) -> bool {
        if uri.is_empty() {
            log_error!("Cannot add an endpoint with an empty uri");
            return false;
        }
        // Traverse one step down at a time
        let mut current_state = &mut self.root_lookup;
        for token in segments(uri) {
            current_state = current_state.next.entry(token.to_owned()).or_default();
        }

        let handler = &mut current_state.handlers[method as usize];
        if handler.is_some() {
            // A handler already exists for that type
            log_error!("A handler is already registered for {:?} {}", method, uri);
            return false;
        }

        *handler = Some(route);

        true
    }

    pub fn invoke<'a>(
        &self,
        request: &HttpRequest<'a>,
        _address: &IpAddress
        ) -> HttpResponse<'_> {
        // The parser only accepts well formed versions, so anything else here is just unsupported
        if !VERSIONS_SUPPORTED.contains(&request.version()) {
            log_error!("505 HTTP Version Not Supported: {:?} for {}", request.version(), request.path());
            return HttpResponseBuilder::new(Status::HttpVersionNotSupported).build();
        }

        let Some(method) = request.method() else {
            log_error!("501 Not Implemented: unrecognized method for {}", request.path());
            return HttpResponseBuilder::new(Status::NotImplemented).build();
        };

        // RFC 9112 6.1: only the chunked transfer coding is understood
        if request.header_value("transfer-encoding").is_some_and(|coding| !coding.eq_ignore_ascii_case("chunked")) {
            log_error!("501 Not Implemented: unsupported transfer coding for {}", request.path());
            return HttpResponseBuilder::new(Status::NotImplemented).build();
        }

        // Forward the request to the path that will handle it
        // Traverse the path
        let path = request.path();
        let found = segments(path).try_fold(&self.root_lookup, |level, token| level.next.get(token));

        // Not found if the path is not implemented, or is an intermediate path with no methods defined
        let Some(path_state) = found.filter(|level| level.handlers.iter().any(Option::is_some)) else {
            log_error!("404 Not Found: {:?} {}", method, path);
            return HttpResponseBuilder::new(Status::NotFound).build();
        };

        // Make sure that the method is actually implemented
        // RFC 9110 9.3.2: HEAD falls back to the GET handler, without the content
        let handler = path_state.handlers[method as usize]
            .as_ref()
            .or_else(|| path_state.handlers[Method::Get as usize].as_ref().filter(|_| method == Method::Head));
        let Some(handler) = handler else {
            log_error!("405 Method Not Allowed: {:?} {}", method, path);
            // RFC 9110 15.5.6: a 405 must list the methods that are allowed
            let mut response = HttpResponseBuilder::new(Status::MethodNotAllowed);
            response.headers_mut().insert("Allow".to_owned(), allowed_methods(&path_state.handlers));
            return response.build();
        };

        // Dispatch
        let mut response = match handler {
            Route::Handler(callback) => callback(request, &self.state),
            Route::File(StaticFile::Cached(response)) => response.borrowed(),
            Route::File(StaticFile::OnDisk(file)) => match load_file_response(file) {
                Ok(response) => response,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    log_error!("404 Not Found: {} is missing for {:?} {}", file.display(), method, path);
                    HttpResponseBuilder::new(Status::NotFound).build()
                }
                Err(e) => {
                    log_error!("500 Internal Server Error: failed to read {}: {}", file.display(), e);
                    HttpResponseBuilder::new(Status::InternalServerError).build()
                }
            },
        };
        if method == Method::Head {
            // The head already has the Content-Length the GET would have sent
            response.strip_body();
        }
        log_info!("{:?} {} -> {}", method, path, response.status_code());
        response
    }

    // The listener's raw request handler: parses the request bytes and returns the response bytes to send
    // A cached response is returned as Cow::Borrowed from self, so the only copy is the one send makes
    fn handle_raw<'s>(&'s self, request: &[u8], addr: IpAddress) -> Cow<'s, [u8]> {
        // Only the head is checked as UTF-8 here, and the body only if the handler reads it, since validating a
        // 4kb body cost more than routing the request
        let (head, rest) = match HttpRequest::split_head(request) {
            Ok(parts) => parts,
            Err(e) => return self.respond(Err(e), &addr),
        };
        // A head that is not UTF-8 has its invalid sequences replaced, and the parser judges what is left
        // Only the head: the body's lengths count the bytes as they were sent, so it must stay as it is
        let head = to_text(head);
        self.respond(HttpRequest::from_parts(&head, rest), &addr)
    }

    fn respond(&self, parsed: Result<HttpRequest<'_>, ParseError>, addr: &IpAddress) -> Cow<'_, [u8]> {
        match parsed {
            // A handler returning a response cached in the state comes back as Cow::Borrowed
            Ok(request) => self.invoke(&request, addr).into_bytes(),
            Err(e) => {
                log_error!("400 Bad Request: {}", e);
                HttpResponseBuilder::new(Status::BadRequest).build().into_bytes()
            }
        }
    }

    // The state is shared by the threads serving each connection, so it must be Sync
    pub fn run(&self, port: i32)
    where
        S: Sync,
    {
        let mut listener = TcpListener::new(self, Self::handle_raw);
        listener.bind(port);
        listener.run();
    }
}

impl Default for Server<()> {
    // Call self.new with an empty state
    fn default() -> Self {
        Self::new(())
    }
}