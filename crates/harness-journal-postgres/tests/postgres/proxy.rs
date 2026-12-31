//! A proxy that breaks connections to the server on cue.

use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgConnectOptions;
use sqlx::postgres::PgSslMode;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::watch;

/// What the proxy does to the next `COMMIT` a client sends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cut {
    /// Passes it on.
    Nothing,
    /// Loses both connections before the server gets it.
    Before,
    /// Loses the client's connection, and gives it to the server only once this has passed.
    Late(Duration),
    /// Loses both connections once the server has answered it.
    Reply,
    /// Gives it to the server and never passes on the answer.
    Silence,
}

/// The simple query `COMMIT` as the protocol frames it.
const COMMIT: &[u8] = b"Q\0\0\0\x0bCOMMIT\0";

/// Stands between a journal and the server.
pub struct Proxy {
    port: u16,
    state: Arc<State>,
}

struct State {
    server: (String, u16),
    /// Whether connections pass; false drops those there are.
    up: watch::Sender<bool>,
    cut: watch::Sender<Cut>,
}

impl Proxy {
    pub async fn start(options: &PgConnectOptions) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(State {
            server: (options.get_host().to_string(), options.get_port()),
            up: watch::Sender::new(true),
            cut: watch::Sender::new(Cut::Nothing),
        });
        tokio::spawn({
            let state = state.clone();
            async move {
                loop {
                    let (client, _) = listener.accept().await.unwrap();
                    tokio::spawn(state.clone().carry(client));
                }
            }
        });
        Self { port, state }
    }

    /// `options`, through this proxy.
    pub fn options(&self, options: PgConnectOptions) -> PgConnectOptions {
        options.host("127.0.0.1").port(self.port).ssl_mode(PgSslMode::Disable)
    }

    pub fn set_up(&self, up: bool) {
        self.state.up.send_replace(up);
    }

    /// Does `cut` to the next `COMMIT`, and nothing to those after it.
    pub fn cut_next(&self, cut: Cut) {
        self.state.cut.send_replace(cut);
    }

    /// Waits until the cut has begun.
    pub async fn has_cut(&self) {
        let mut cut = self.state.cut.subscribe();
        cut.wait_for(|cut| *cut == Cut::Nothing).await.unwrap();
    }
}

impl State {
    async fn carry(self: Arc<Self>, client: TcpStream) {
        let mut up = self.up.subscribe();
        if !*up.borrow_and_update() {
            return;
        }
        let (host, port) = &self.server;
        let server = TcpStream::connect((host.as_str(), *port)).await.unwrap();
        let (from_client, to_client) = client.into_split();
        let (from_server, to_server) = server.into_split();
        tokio::select! {
            _ = up.wait_for(|up| !up) => {}
            () = self.pass(from_client, to_client, from_server, to_server) => {}
        }
    }

    async fn pass(
        &self,
        mut from_client: OwnedReadHalf,
        mut to_client: OwnedWriteHalf,
        mut from_server: OwnedReadHalf,
        mut to_server: OwnedWriteHalf,
    ) {
        let (mut sent, mut answer) = (vec![0; 1 << 16], vec![0; 1 << 16]);
        loop {
            tokio::select! {
                read = from_client.read(&mut sent) => {
                    let Ok(read @ 1..) = read else { return };
                    let cut = match sent[..read].ends_with(COMMIT) {
                        true => self.cut.send_replace(Cut::Nothing),
                        false => Cut::Nothing,
                    };
                    match cut {
                        Cut::Nothing => {}
                        Cut::Before => return,
                        Cut::Late(wait) => {
                            drop((from_client, to_client));
                            tokio::time::sleep(wait).await;
                            to_server.write_all(&sent[..read]).await.unwrap();
                            let _ = from_server.read(&mut answer).await;
                            return;
                        }
                        Cut::Reply => {
                            to_server.write_all(&sent[..read]).await.unwrap();
                            assert!(from_server.read(&mut answer).await.unwrap() > 0);
                            return;
                        }
                        Cut::Silence => {
                            to_server.write_all(&sent[..read]).await.unwrap();
                            std::future::pending::<()>().await;
                        }
                    }
                    if to_server.write_all(&sent[..read]).await.is_err() {
                        return;
                    }
                }
                read = from_server.read(&mut answer) => {
                    let Ok(read @ 1..) = read else { return };
                    if to_client.write_all(&answer[..read]).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}
