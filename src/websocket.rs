use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use crate::protocol::{execute_protocol_text, member_snapshot_message, snapshot_message};
use crate::state::{AppState, WsPrincipal};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_WS_FRAME_BYTES: u64 = 1024 * 1024;

pub fn handle_websocket(
    stream: TcpStream,
    state: Arc<AppState>,
    principal: WsPrincipal,
) -> std::io::Result<()> {
    stream.set_read_timeout(None)?;
    let mut read_stream = stream.try_clone()?;
    let mut write_stream = stream;

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let is_member = matches!(principal, WsPrincipal::Member { .. });
    let member_scope = match &principal {
        WsPrincipal::Member {
            session_id,
            agent_id,
        } => Some((session_id.clone(), agent_id.clone())),
        WsPrincipal::God => None,
    };
    let client_id = state.register_ws_client(tx.clone(), principal);

    let writer = std::thread::spawn(move || {
        while let Ok(msg) = rx.recv() {
            if send_text(&mut write_stream, &msg).is_err() {
                break;
            }
        }
    });

    let snapshot = match &member_scope {
        Some((session_id, agent_id)) => member_snapshot_message(&state, session_id, agent_id),
        None => snapshot_message(&state),
    };
    let _ = tx.send(snapshot.to_string());

    loop {
        match read_text_frame(&mut read_stream) {
            Ok(Some(message)) => {
                if is_member {
                    continue;
                }
                let text = message.trim();
                if text.is_empty() {
                    continue;
                }
                let response = execute_protocol_text(Arc::clone(&state), text);
                if tx.send(response.to_string()).is_err() {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }

    state.unregister_ws_client(client_id);
    drop(tx);
    let _ = writer.join();
    Ok(())
}

pub fn websocket_accept_key(key: &str) -> String {
    let mut bytes = Vec::with_capacity(key.len() + WS_GUID.len());
    bytes.extend_from_slice(key.trim().as_bytes());
    bytes.extend_from_slice(WS_GUID.as_bytes());
    base64_encode(&sha1(&bytes))
}

pub(crate) fn read_text_frame(stream: &mut TcpStream) -> std::io::Result<Option<String>> {
    let mut header = [0_u8; 2];
    if let Err(err) = stream.read_exact(&mut header) {
        return if err.kind() == std::io::ErrorKind::UnexpectedEof {
            Ok(None)
        } else {
            Err(err)
        };
    }

    let opcode = header[0] & 0x0f;
    if opcode == 0x8 {
        return Ok(None);
    }
    if opcode != 0x1 {
        return Ok(Some(String::new()));
    }

    let masked = header[1] & 0x80 != 0;
    let mut len = (header[1] & 0x7f) as u64;
    if len == 126 {
        let mut extended = [0_u8; 2];
        stream.read_exact(&mut extended)?;
        len = u16::from_be_bytes(extended) as u64;
    } else if len == 127 {
        let mut extended = [0_u8; 8];
        stream.read_exact(&mut extended)?;
        len = u64::from_be_bytes(extended);
    }
    if len > MAX_WS_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "websocket frame too large",
        ));
    }

    let mut mask = [0_u8; 4];
    if masked {
        stream.read_exact(&mut mask)?;
    }

    let mut payload = vec![0_u8; len as usize];
    stream.read_exact(&mut payload)?;
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }

    Ok(Some(String::from_utf8_lossy(&payload).to_string()))
}

pub(crate) fn send_text(stream: &mut TcpStream, text: &str) -> std::io::Result<()> {
    let payload = text.as_bytes();
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x81);
    match payload.len() {
        len if len < 126 => frame.push(len as u8),
        len if len <= u16::MAX as usize => {
            frame.push(126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            frame.push(127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame)
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = *bytes.get(i + 1).unwrap_or(&0);
        let b2 = *bytes.get(i + 2).unwrap_or(&0);

        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0b0000_0011) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0b0000_1111) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0b0011_1111) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xefcdab89;
    let mut h2: u32 = 0x98badcfe;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xc3d2e1f0;

    let bit_len = (input.len() as u64) * 8;
    let mut data = input.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in data.chunks(64) {
        let mut w = [0_u32; 80];
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = h0;
        let mut b = h1;
        let mut c = h2;
        let mut d = h3;
        let mut e = h4;

        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0_u8; 20];
    out[..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    use super::{MAX_WS_FRAME_BYTES, read_text_frame, websocket_accept_key};

    #[test]
    fn websocket_accept_matches_rfc_example() {
        assert_eq!(
            websocket_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn rejects_oversized_frames_before_allocating_payload() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let writer = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).expect("connect");
            stream.write_all(&[0x81, 127]).expect("header");
            stream
                .write_all(&(MAX_WS_FRAME_BYTES + 1).to_be_bytes())
                .expect("length");
        });
        let (mut stream, _) = listener.accept().expect("accept");
        let err = read_text_frame(&mut stream).expect_err("oversized frame should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        writer.join().expect("writer");
    }
}
