use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::thread;

use color_eyre::eyre::{self, eyre};
use test_util::prelude::sim_assert_eq;

use super::UreqFetcher;
use crate::fetch::HttpFetcher as _;

/// Answers the requests of one connection until the client closes it, and counts them.
fn serve_one_connection(listener: &TcpListener) -> std::io::Result<usize> {
    let (mut stream, _) = listener.accept()?;
    let mut lines = BufReader::new(stream.try_clone()?).lines();
    let mut served = 0;
    while let Some(request) = lines.next().transpose()? {
        for header in lines.by_ref() {
            if header?.is_empty() {
                break;
            }
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{request}",
            request.len()
        )?;
        served += 1;
    }
    Ok(served)
}

#[test]
fn downloads_from_one_host_share_a_connection() -> eyre::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = thread::spawn(move || serve_one_connection(&listener));

    let fetcher = UreqFetcher::new();
    for name in ["deployment", "service"] {
        let body = fetcher.fetch(&format!("{base}/{name}.json"))?;
        let request = format!("GET /{name}.json HTTP/1.1");
        sim_assert_eq!(have: body, want: Some(request.into_bytes()));
    }
    drop(fetcher);

    let answered = server.join().map_err(|_| eyre!("the server panicked"))??;
    sim_assert_eq!(have: answered, want: 2);
    Ok(())
}
