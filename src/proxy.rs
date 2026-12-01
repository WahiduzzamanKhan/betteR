//! `better --lsp-stdio -f kernel.json`: bridges an editor's stdio LSP client
//! to the LSP server of a running ark kernel. Lets the VS Code extension talk
//! to ark's live-session LSP without needing a ZeroMQ client of its own.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::jupyter::{comm_target, Channel, ConnectionInfo, KernelClient};

pub fn run(info: &ConnectionInfo) -> Result<()> {
    let client = KernelClient::connect(info)?;
    // Longer than the REPL's 60 s and 15 s: the proxy starts while the kernel is still booting.
    client.wait_ready(Some(Duration::from_secs(120)), || None, |_| {})?;
    let (comm_id, port) = client.start_server_comm(comm_target::LSP, Duration::from_secs(30), || None, |_| {})?;
    let tcp = TcpStream::connect(("127.0.0.1", port)).context("connecting to ark LSP")?;

    let mut to_server = tcp.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut to_server);
        let _ = to_server.shutdown(Shutdown::Write);
    });

    // Stdout is line-buffered and LSP bodies don't end in newlines, so flush
    // every chunk explicitly.
    let mut from_server = tcp;
    let mut stdout = std::io::stdout().lock();
    let mut buf = [0u8; 64 * 1024];
    let copied: Result<()> = (|| {
        loop {
            let n = from_server.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            stdout.write_all(&buf[..n])?;
            stdout.flush()?;
        }
    })();
    // Close our lsp comm: ark runs a server thread per comm, and the language
    // client restarts this bridge often.
    let _ = client.send(Channel::Shell, "comm_close", serde_json::json!({ "comm_id": comm_id, "data": {} }));
    // The client has to live until the `comm_close` above is sent; dropping
    // it closes the Jupyter sockets. (Its heartbeat thread keeps pinging
    // until the process exits, which it does next.)
    drop(client);
    copied
}
