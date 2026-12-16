// loded: the lode database engine — an out-of-process database backend.
//
// A client (the lvim-db Neovim plugin, the lode GUI, or anything else) spawns
// this binary and speaks newline-delimited JSON (see rpc.rs) over its
// stdin/stdout. A tokio multi-thread runtime drives every driver's async I/O;
// each incoming request is handled on its own task, so a slow query never
// blocks the handshake, another connection, or a cancel. A single writer task
// serialises all output lines (responses + notifications) so they never
// interleave. When stdin reaches EOF (the client exited) the engine shuts down.
//
// The engine is CRASH-ISOLATED from its client: a driver panic or a
// C-dependency abort takes down this process, not the editor — the client
// notices the pipe close, reports it, and can respawn.

mod access;
mod audit;
mod dashboard;
mod driver;
mod drivers;
mod dsn;
mod external;
mod mcp;
mod net;
mod proxy;
mod registry;
mod rpc;
mod runner;
mod secret;
#[cfg(feature = "aws")]
mod sigv4;
mod server;
mod spec;
mod split;
mod store;
mod vault;
#[cfg(feature = "tls")]
mod tls;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::rpc::Request;
use crate::server::Server;

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    // Install the process-wide rustls crypto provider once, before any TLS use.
    #[cfg(feature = "tls")]
    tls::install_crypto_provider();

    // The single output writer: every task sends its response/notification line
    // here, and this task writes them to stdout in order.
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = rx.recv().await {
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if stdout.write_all(b"\n").await.is_err() {
                break;
            }
            let _ = stdout.flush().await;
        }
    });

    // Awaited: building the server asks every registered driver PROGRAM to
    // describe itself, so the registry is complete before anything is served.
    let server = Server::new(tx).await;

    // `loded --mcp` speaks the Model Context Protocol on this same stdio
    // instead of lode's own. The SAME `Server` underneath — same drivers, same
    // store, same classify, same policy, same audit log — because an MCP server
    // with its own path to the database is an MCP server with its own bugs and
    // its own permissions.
    if std::env::args().any(|a| a == "--mcp") {
        let role = server::AgentRole::from_env();
        // On stderr, which is not the protocol channel: whoever started this
        // should be able to see what it was started AS without parsing JSON.
        eprintln!("lode MCP server — role: {}", role.label());
        let mcp = mcp::Mcp::new(server.clone(), role);
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // One at a time, in order. An MCP client may pipeline, but a
            // language model's tools are a conversation: answering the second
            // before the first would let it read a table it has not opened yet.
            if let Some(reply) = mcp.handle(line).await {
                server.send_line(reply);
            }
        }
        drop(server);
        let _ = writer.await;
        return;
    }

    // Bytes, not `lines()`: a line that is not UTF-8 makes `next_line` return an
    // error, and the loop below would take that for EOF and shut the engine
    // down under its client. Lossy decoding turns it into a malformed request.
    let mut input = BufReader::new(tokio::io::stdin());
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match input.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&buf);
        let line = text.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Request>(line) {
            Ok(req) => {
                let server = server.clone();
                tokio::spawn(async move {
                    server.handle(req).await;
                });
            }
            Err(e) => {
                // Answer it if it carries an id — a client waiting on that id
                // would otherwise wait forever. Without one there is nobody to
                // correlate a response to, so it goes to stderr only.
                match rpc::reject_malformed(line, &e.to_string()) {
                    Some(reply) => server.send_line(reply),
                    None => eprintln!("loded: ignored a malformed line: {e}"),
                }
            }
        }
    }

    // stdin closed → Neovim is gone. Drop the server (closing connections' tasks
    // as their Arcs die) and let the writer drain.
    drop(server);
    let _ = writer.await;
}
