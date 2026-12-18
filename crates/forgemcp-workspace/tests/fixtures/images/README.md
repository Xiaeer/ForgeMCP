# Image validation fixtures

These original 16 × 16 samples were generated locally with Pillow 12.0.0.
The first RGB frame has pixel `(x * 17, y * 17, (x + y) * 8)` at `(x, y)`;
the second frame is solid `(30, 120, 240)`.

- `rgb.png`: default PNG encoding.
- `gray16.png`: 16-bit grayscale, sample value `(y * 16 + x) * 257`.
- `adam7.png`: the first RGB frame encoded using the seven Adam7 passes, filter 0 and Python zlib, then verified with Pillow.
- `baseline.jpg`, `progressive.jpg`: JPEG quality 85, respectively sequential and progressive.
- `restart.jpg`: JPEG quality 85, no subsampling, one MCU per restart interval.
- `lossless.webp`, `lossy.webp`: WebP lossless and quality 85.
- `animated.png`, `animated.gif`, `animated.webp`: two frames, 100 ms per frame, infinite loop; WebP uses lossless encoding.
- `animated-default.png`: PNG with the first frame as an independent default image and the second frame as the animation.

All frames were loaded with Pillow after generation. Tests use frozen bytes so
normal verification does not require Pillow or rely on the Rust decoder's encoder.
