use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Socks5Observation {
    pub domain: Option<String>,
    pub port: u16,
    pub atyp: u8,
    pub allowed: bool,
}

pub struct Socks5Server {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Socks5Server {
    pub fn proxy_url(&self) -> String {
        format!("socks5h://127.0.0.1:{}", self.port)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Socks5Server {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn spawn_socks5(
    allowed_host: &'static str,
    allowed_port: u16,
    target_port: u16,
    observations: Arc<Mutex<Vec<Socks5Observation>>>,
) -> io::Result<Socks5Server> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((client, _)) => {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let obs = Arc::clone(&observations);
                    thread::spawn(move || {
                        let _ =
                            handle_client(client, allowed_host, allowed_port, target_port, &obs);
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    Ok(Socks5Server {
        port,
        stop,
        handle: Some(handle),
    })
}

fn handle_client(
    mut client: TcpStream,
    allowed_host: &str,
    allowed_port: u16,
    target_port: u16,
    observations: &Arc<Mutex<Vec<Socks5Observation>>>,
) -> io::Result<()> {
    let _ = client.set_nonblocking(false);
    let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = client.set_write_timeout(Some(Duration::from_secs(5)));

    let mut head = [0u8; 2];
    client.read_exact(&mut head)?;
    if head[0] != 5 {
        return Ok(());
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods)?;
    if !methods.contains(&0) {
        let _ = client.write_all(&[5, 0xff]);
        return Ok(());
    }
    client.write_all(&[5, 0])?;

    let mut req = [0u8; 4];
    client.read_exact(&mut req)?;
    if req[0] != 5 || req[1] != 1 {
        let _ = client.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]);
        return Ok(());
    }
    let atyp = req[3];
    let domain = match atyp {
        3 => {
            let mut dlen = [0u8; 1];
            client.read_exact(&mut dlen)?;
            let mut buf = vec![0u8; dlen[0] as usize];
            client.read_exact(&mut buf)?;
            Some(String::from_utf8_lossy(&buf).into_owned())
        }
        1 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip)?;
            None
        }
        4 => {
            let mut ip = [0u8; 16];
            client.read_exact(&mut ip)?;
            None
        }
        _ => {
            let _ = client.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0]);
            return Ok(());
        }
    };
    let mut port_buf = [0u8; 2];
    client.read_exact(&mut port_buf)?;
    let port = u16::from_be_bytes(port_buf);

    let allowed = atyp == 3
        && port == allowed_port
        && domain
            .as_deref()
            .is_some_and(|host| host.eq_ignore_ascii_case(allowed_host));
    observations
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Socks5Observation {
            domain,
            port,
            atyp,
            allowed,
        });
    if !allowed {
        let _ = client.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]);
        return Ok(());
    }

    let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", target_port)) else {
        let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
        return Ok(());
    };
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])?;
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let _ = client.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = upstream.set_read_timeout(Some(Duration::from_secs(10)));

    let mut c_read = client.try_clone()?;
    let mut u_write = upstream.try_clone()?;
    let relay = thread::spawn(move || {
        let _ = io::copy(&mut c_read, &mut u_write);
        let _ = u_write.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut upstream, &mut client);
    let _ = client.shutdown(Shutdown::Write);
    let _ = relay.join();
    Ok(())
}
