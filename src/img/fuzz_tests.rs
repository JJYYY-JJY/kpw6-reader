//! Robustness: mutated images must decode or fail, never panic (release builds abort on panic,
//! and prefetch threads decode). Slow, so ignored by default:
//! `cargo test --release -- --ignored --nocapture`.

#[test]
#[ignore]
fn mutated_images_never_panic() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/generated");
    let mut ran = 0;
    for f in ["dark.jpg", "page_tall_lossless.webp", "page_tall.webp", "page_tall.jpg", "color.jpg"] {
        let Ok(orig) = std::fs::read(format!("{dir}/{f}")) else { continue };
        ran += 1;
        let mut st = 0x9E37_79B9u32;
        let mut rnd = |n: usize| {
            st ^= st << 13;
            st ^= st >> 17;
            st ^= st << 5;
            st as usize % n.max(1)
        };
        let iters = if orig.len() > 500_000 { 150 } else { 1500 };
        let (mut ok, mut err) = (0, 0);
        for i in 0..iters {
            let mut m = orig.clone();
            if i % 8 == 0 {
                m.truncate(rnd(m.len()));
            } else {
                for _ in 0..1 + rnd(6) {
                    // Headers live at the front: hit them more often.
                    let at = if rnd(3) == 0 { rnd(m.len().min(2048)) } else { rnd(m.len()) };
                    m[at] = rnd(256) as u8;
                }
            }
            // Alternate the luma route and the colour route (chroma planes + img::color).
            let color = i % 2 == 1;
            match std::panic::catch_unwind(|| {
                super::decode::decode_gray_with(&m, super::decode::WebpDecoder::Libwebp, color)
            }) {
                Ok(Ok(_)) => ok += 1,
                Ok(Err(_)) => err += 1,
                Err(_) => panic!("{f}: decoder panicked on mutation {i}"),
            }
        }
        elog!("{f}: {ok} decoded, {err} rejected");
    }
    assert!(ran > 0, "no test images in {dir} (generate testdata first)");
}
