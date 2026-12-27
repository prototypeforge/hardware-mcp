//! The smallest PNG writer that does the job: one bit a pixel, not compressed.

fn crc(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn chunk(file: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    file.extend((data.len() as u32).to_be_bytes());
    let start = file.len();
    file.extend(kind);
    file.extend(data);
    let sum = crc(&file[start..]);
    file.extend(sum.to_be_bytes());
}

/// A PNG of `width` by `height` pixels, white where `white` says so and black elsewhere.
pub fn encode(width: usize, height: usize, white: impl Fn(usize, usize) -> bool) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width.div_ceil(8) + 1) * height);
    for y in 0..height {
        raw.push(0); // no filter
        for start in (0..width).step_by(8) {
            let bits = (start..(start + 8).min(width))
                .fold(0u8, |bits, x| bits | (u8::from(white(x, y)) << (7 - (x - start))));
            raw.push(bits);
        }
    }
    // A zlib stream of stored blocks.
    let mut packed = vec![0x78, 0x01];
    let mut blocks = raw.chunks(0xFFFF).peekable();
    while let Some(block) = blocks.next() {
        packed.push(u8::from(blocks.peek().is_none()));
        packed.extend((block.len() as u16).to_le_bytes());
        packed.extend((!(block.len() as u16)).to_le_bytes());
        packed.extend(block);
    }
    let (a, b) = raw.iter().fold((1u32, 0u32), |(a, b), byte| {
        let a = (a + u32::from(*byte)) % 65_521;
        (a, (b + a) % 65_521)
    });
    packed.extend(((b << 16) | a).to_be_bytes());

    let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend((width as u32).to_be_bytes());
    header.extend((height as u32).to_be_bytes());
    header.extend([1, 0, 0, 0, 0]); // one bit, grey, deflate, no filter, not interlaced
    chunk(&mut file, b"IHDR", &header);
    chunk(&mut file, b"IDAT", &packed);
    chunk(&mut file, b"IEND", &[]);
    file
}
