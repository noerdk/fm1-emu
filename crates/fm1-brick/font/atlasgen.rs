// Rasterises Barlow and Press Start 2P (both SIL OFL 1.1) into the port's glyph atlas: printable
// ASCII at a few pixel sizes. atlasgen <Barlow-SemiBold.ttf> <Barlow-Bold.ttf> <PressStart2P-Regular.ttf> <out>
use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let semi = std::fs::read(&a[1]).unwrap();
    let bold = std::fs::read(&a[2]).unwrap();
    let pixel = std::fs::read(&a[3]).unwrap();
    let semi = FontRef::try_from_slice(&semi).unwrap();
    let bold = FontRef::try_from_slice(&bold).unwrap();
    let pixel = FontRef::try_from_slice(&pixel).unwrap();
    // (face, px, only capitals and digits, hard edges); the pixel font at multiples of its 8 px grid
    let sizes: [(&FontRef, f32, bool, bool); 9] = [(&semi, 16.0, false, false), (&semi, 20.0, false, false), (&semi, 26.0, false, false), (&bold, 34.0, false, false), (&bold, 44.0, false, false), (&bold, 104.0, true, false), (&pixel, 16.0, false, true), (&pixel, 24.0, false, true), (&bold, 22.0, false, false)];
    let mut out = b"FMF1".to_vec();
    out.push(sizes.len() as u8);
    for (font, px, caps, hard) in sizes {
        let f = font.as_scaled(PxScale::from(px));
        let (asc, desc) = (f.ascent(), f.descent());
        let line = (asc - desc + f.line_gap()).ceil() as u16;
        out.extend((px as u16).to_le_bytes());
        out.extend(line.to_le_bytes());
        out.extend((asc.ceil() as u16).to_le_bytes());
        for c in 32u8..127 {
            let ch = c as char;
            let id = f.glyph_id(ch);
            let adv = f.h_advance(id).round() as u8;
            let keep = !caps || ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '+';
            let g = id.with_scale_and_position(PxScale::from(px), ab_glyph::point(0.0, asc.ceil()));
            let outline = if keep { font.outline_glyph(g) } else { None };
            match outline {
                Some(o) => {
                    let b = o.px_bounds();
                    let (w, h) = (b.width() as usize, b.height() as usize);
                    let mut px = vec![0u8; w * h];
                    o.draw(|x, y, v| {
                        let i = y as usize * w + x as usize;
                        if i < px.len() { px[i] = if hard { if v >= 0.5 { 255 } else { 0 } } else { (v.clamp(0.0, 1.0) * 255.0).round() as u8 }; }
                    });
                    out.extend([adv, b.min.x as i8 as u8, b.min.y as i8 as u8, w as u8, h as u8]);
                    out.extend(px);
                }
                None => out.extend([adv, 0, 0, 0, 0]),
            }
        }
    }
    std::fs::write(&a[4], &out).unwrap();
    eprintln!("{} bytes", out.len());
}
