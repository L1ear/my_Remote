//! The framecrc slave is flushed before its matching raw H.264 payload.
//! Pipe reads may split one access unit or span multiple access units.
use std::io::{self, BufRead, Read};

pub(super) fn read_packets(
    metadata: impl BufRead,
    mut payload: impl Read,
    mut deliver: impl FnMut(Vec<u8>) -> bool,
) -> io::Result<()> {
    for line in metadata.lines() {
        let line = line?;
        if line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(',').map(str::trim);
        let size = match fields.next() {
            Some("0") => fields.nth(3).and_then(|s| s.parse::<usize>().ok()),
            _ => None,
        }
        .filter(|n| (1..=64 * 1024 * 1024).contains(n))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad framecrc record"))?;
        let mut packet = vec![0; size];
        payload.read_exact(&mut packet)?;
        if !deliver(packet) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_idr_and_following_frame_are_distinct() {
        let metadata = b"#tb 0: 1/60\n0, 0, 0, 1, 473850, 0xabcd\n0, 1, 1, 1, 5, 0x1234, F=0x0\n";
        let idr = vec![5; 473850];
        let next = [0, 0, 1, 65, 99];
        let parts = idr[..65536].chain(&idr[65536..]).chain(&next[..]);
        let mut packets = Vec::new();
        read_packets(&metadata[..], parts, |p| {
            packets.push(p);
            true
        })
        .unwrap();
        assert_eq!(packets, [idr, next.to_vec()]);
    }

    #[test]
    fn rejects_invalid_lengths_and_incomplete_payloads() {
        for n in ["-1", "0", "67108865", "broken", "10"] {
            let line = format!("0,0,0,1,{n},0x01\n");
            assert!(read_packets(line.as_bytes(), &b"short"[..], |_| panic!()).is_err());
        }
    }
}
