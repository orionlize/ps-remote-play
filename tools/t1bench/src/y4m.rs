// SPDX-License-Identifier: AGPL-3.0-only
//! YUV4MPEG2 (`ffmpeg -f yuv4mpegpipe -pix_fmt yuv420p`) reading and
//! writing, 8-bit 4:2:0 only.

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use interp::Frame;

pub struct Reader {
    inner: Box<dyn BufRead>,
    pub width: u32,
    pub height: u32,
    /// Frame rate as a fraction.
    pub rate: (u32, u32),
}

impl Reader {
    /// Opens a file, or standard input for "-".
    pub fn open(path: &Path) -> Result<Reader> {
        let inner: Box<dyn BufRead> = if path == Path::new("-") {
            Box::new(BufReader::with_capacity(1 << 20, io::stdin()))
        } else {
            let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
            Box::new(BufReader::with_capacity(1 << 20, file))
        };
        Reader::new(inner).with_context(|| format!("reading {}", path.display()))
    }

    fn new(mut inner: Box<dyn BufRead>) -> Result<Reader> {
        let mut line = Vec::new();
        inner.read_until(b'\n', &mut line)?;
        let line = String::from_utf8(line).context("header is not text")?;
        let mut tokens = line.trim_end().split(' ');
        ensure!(tokens.next() == Some("YUV4MPEG2"), "not a YUV4MPEG2 stream");
        let (mut width, mut height, mut rate) = (0, 0, (0, 0));
        for token in tokens {
            let Some((tag, value)) = token.split_at_checked(1) else {
                continue;
            };
            match tag {
                "W" => width = value.parse().context("bad width")?,
                "H" => height = value.parse().context("bad height")?,
                "F" => {
                    let (n, d) = value.split_once(':').context("bad frame rate")?;
                    rate = (
                        n.parse().context("bad frame rate")?,
                        d.parse().context("bad frame rate")?,
                    );
                }
                "C" => {
                    if !matches!(value, "420" | "420jpeg" | "420mpeg2" | "420paldv") {
                        bail!("colour space C{value} is not 8-bit 4:2:0 (use -pix_fmt yuv420p)");
                    }
                }
                "I" if value != "p" && value != "?" => {
                    log::warn!("interlaced input (I{value}), treated as progressive")
                }
                _ => {}
            }
        }
        ensure!(
            width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0,
            "bad frame size {width}x{height}"
        );
        ensure!(rate.0 > 0 && rate.1 > 0, "no frame rate in the header");
        Ok(Reader {
            inner,
            width,
            height,
            rate,
        })
    }

    pub fn fps(&self) -> f64 {
        f64::from(self.rate.0) / f64::from(self.rate.1)
    }

    /// The next frame, or `None` at the end.
    pub fn read(&mut self) -> Result<Option<Frame>> {
        let mut line = Vec::new();
        if self.inner.read_until(b'\n', &mut line)? == 0 {
            return Ok(None);
        }
        ensure!(line.starts_with(b"FRAME"), "bad frame header");
        let mut frame = Frame::new(self.width, self.height);
        match self.inner.read_exact(&mut frame.data) {
            Ok(()) => Ok(Some(frame)),
            // A cut-off last frame, as when a pipe is interrupted.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                log::warn!("input ends inside a frame");
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }
}

pub struct Writer {
    inner: BufWriter<File>,
}

impl Writer {
    pub fn create(path: &Path, width: u32, height: u32, rate: (u32, u32)) -> Result<Writer> {
        let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut inner = BufWriter::with_capacity(1 << 20, file);
        writeln!(
            inner,
            "YUV4MPEG2 W{width} H{height} F{}:{} Ip A1:1 C420jpeg",
            rate.0, rate.1
        )?;
        Ok(Writer { inner })
    }

    pub fn write(&mut self, frame: &Frame) -> Result<()> {
        self.inner.write_all(b"FRAME\n")?;
        self.inner.write_all(&frame.data)?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.inner.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("t1bench-y4m-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.y4m");
        let mut frame = Frame::new(4, 2);
        frame
            .data
            .iter_mut()
            .enumerate()
            .for_each(|(i, b)| *b = i as u8);
        let mut w = Writer::create(&path, 4, 2, (60000, 1001)).unwrap();
        w.write(&frame).unwrap();
        w.write(&frame).unwrap();
        w.finish().unwrap();
        let mut r = Reader::open(&path).unwrap();
        assert_eq!((r.width, r.height, r.rate), (4, 2, (60000, 1001)));
        assert_eq!(r.read().unwrap().unwrap(), frame);
        assert_eq!(r.read().unwrap().unwrap(), frame);
        assert!(r.read().unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_other_formats() {
        let header = |h: &str| Reader::new(Box::new(io::Cursor::new(h.as_bytes().to_vec())));
        assert!(header("YUV4MPEG2 W4 H2 F30:1 C420p10\n").is_err());
        assert!(header("YUV4MPEG2 W4 H2 F30:1 C444\n").is_err());
        assert!(header("YUV4MPEG2 W5 H2 F30:1\n").is_err());
        assert!(header("YUV4MPEG2 W4 H2\n").is_err());
        assert!(header("P6\n").is_err());
        assert!(header("YUV4MPEG2 W4 H2 F30:1 Ip A1:1 C420jpeg XYSCSS=420JPEG\n").is_ok());
    }
}
