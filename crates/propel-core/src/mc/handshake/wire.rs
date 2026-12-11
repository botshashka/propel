//! Client-side packet builders for tests (here and the forwarder's).

use crate::mc::slp::write_varint;

pub fn string(out: &mut Vec<u8>, s: &[u8]) {
    write_varint(out, s.len() as i32);
    out.extend_from_slice(s);
}

pub fn frame(id: i32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    write_varint(&mut body, id);
    body.extend_from_slice(payload);
    let mut out = Vec::new();
    write_varint(&mut out, body.len() as i32);
    out.extend(body);
    out
}

pub fn handshake(protocol: i32, address: &[u8], port: u16, next: i32) -> Vec<u8> {
    let mut p = Vec::new();
    write_varint(&mut p, protocol);
    string(&mut p, address);
    p.extend_from_slice(&port.to_be_bytes());
    write_varint(&mut p, next);
    frame(0, &p)
}

/// Login Start as 1.20.2+ sends it: the name, then the player's UUID.
pub fn login_start(name: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    string(&mut p, name);
    p.extend_from_slice(&[0x11; 16]);
    frame(0, &p)
}

pub fn login(protocol: i32, address: &str, port: u16, next: i32, name: &str) -> Vec<u8> {
    let mut b = handshake(protocol, address.as_bytes(), port, next);
    b.extend(login_start(name.as_bytes()));
    b
}
