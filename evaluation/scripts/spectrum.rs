//! Read contiguous 2048-sample f64 LE frames and write their one-sided FFT magnitudes as f64 LE.
// Compile the repository FFT directly so the helper needs no public DSP API.
#[allow(dead_code)]
#[path = "../../src/dsp/complex.rs"]
mod complex;
#[allow(dead_code)]
#[path = "../../src/dsp/fft.rs"]
mod fft;
#[path = "../../src/dsp/fft_kernel.rs"]
mod fft_kernel;

use complex::Complex;
use fft::Fft;
use std::io::{self, BufWriter, Read, Write};

const SIZE: usize = 2048;

fn main() -> io::Result<()> {
    let mut input = Vec::new();
    io::stdin().lock().read_to_end(&mut input)?;
    let frames = input.chunks_exact(SIZE * size_of::<f64>());
    if input.is_empty() || !frames.remainder().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected whole 2048-sample frames",
        ));
    }

    let fft = Fft::new(SIZE);
    let mut data = vec![Complex::default(); SIZE];
    let mut magnitudes = [0.0; SIZE / 2 + 1];
    let mut output = BufWriter::new(io::stdout().lock());
    for frame in frames {
        for (value, bytes) in data.iter_mut().zip(frame.chunks_exact(size_of::<f64>())) {
            *value = Complex {
                re: f64::from_le_bytes(bytes.try_into().unwrap()),
                im: 0.0,
            };
        }
        fft.forward(&mut data);
        Complex::magnitudes(&data[..=SIZE / 2], &mut magnitudes);
        for magnitude in magnitudes {
            output.write_all(&magnitude.to_le_bytes())?;
        }
    }
    output.flush()
}
