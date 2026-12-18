use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    process::{Command, Stdio},
    slice,
};

use anyhow::{Context, Result, ensure};

unsafe extern "C" {
    fn muni_jpeg_resize(
        context: *mut c_void,
        read: extern "C" fn(*mut c_void, *mut u8, usize) -> usize,
        write: extern "C" fn(*mut c_void, *const u8, usize) -> c_int,
        error: extern "C" fn(*mut c_void, *const c_char),
        width: c_uint,
    ) -> c_int;
}

struct Stream<'a> {
    input: &'a mut dyn Read,
    output: &'a mut dyn Write,
    error: Option<io::Error>,
}

extern "C" fn read(context: *mut c_void, bytes: *mut u8, size: usize) -> usize {
    // The native call owns its streaming buffer and does not retain the Rust context.
    let (stream, bytes) = unsafe {
        (
            &mut *context.cast::<Stream<'_>>(),
            slice::from_raw_parts_mut(bytes, size),
        )
    };
    loop {
        match stream.input.read(bytes) {
            Ok(size) => return size,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                stream.error = Some(error);
                return 0;
            }
        }
    }
}

extern "C" fn write(context: *mut c_void, bytes: *const u8, size: usize) -> c_int {
    let (stream, bytes) = unsafe {
        (
            &mut *context.cast::<Stream<'_>>(),
            slice::from_raw_parts(bytes, size),
        )
    };
    match stream
        .output
        .write_all(bytes)
        .and_then(|()| stream.output.flush())
    {
        Ok(()) => 1,
        Err(error) => {
            stream.error = Some(error);
            0
        }
    }
}

extern "C" fn error(context: *mut c_void, message: *const c_char) {
    let (stream, message) =
        unsafe { (&mut *context.cast::<Stream<'_>>(), CStr::from_ptr(message)) };
    if stream.error.is_none() {
        stream.error = Some(io::Error::new(
            io::ErrorKind::InvalidData,
            message.to_string_lossy().into_owned(),
        ));
    }
}

pub(crate) fn resize(input: &mut dyn Read, output: &mut dyn Write, width: u32) -> Result<bool> {
    ensure!(width > 0, "JPEG width must be positive");
    let mut stream = Stream {
        input,
        output,
        error: None,
    };
    // The native implementation calls all three callbacks synchronously. Its error jump
    // stays within C, after the callback that reported the error has returned.
    let result = unsafe {
        muni_jpeg_resize(
            (&mut stream as *mut Stream<'_>).cast(),
            read,
            write,
            error,
            width,
        )
    };
    match result {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(stream
            .error
            .unwrap_or_else(|| io::Error::other("JPEG resize failed"))
            .into()),
    }
}

pub(crate) fn optimize(input: &mut File) -> Result<File> {
    input.rewind()?;
    let mut output = tempfile::tempfile()?;
    // jpegtran defaults to a sequential scan. -copy all preserves the JPEG's metadata.
    let status = Command::new("jpegtran")
        .args(["-copy", "all", "-optimize", "-strict"])
        .stdin(Stdio::from(input.try_clone()?))
        .stdout(Stdio::from(output.try_clone()?))
        .stderr(Stdio::null())
        .status()
        .context("Start jpegtran to optimize the JPEG")?;
    ensure!(
        status.success(),
        "jpegtran could not optimize this JPEG ({status})"
    );
    ensure!(
        is_baseline(&mut output)?,
        "This JPEG cannot be converted to baseline without altering its image data"
    );
    output.rewind()?;
    Ok(output)
}

fn is_baseline(file: &mut File) -> io::Result<bool> {
    file.rewind()?;
    let mut field = [0u8; 2]; // JPEG marker and segment-length fields are two bytes.
    file.read_exact(&mut field)?;
    if field != [0xff, 0xd8] {
        return Ok(false);
    }
    loop {
        file.read_exact(&mut field)?;
        if field[0] != 0xff {
            return Ok(false);
        }
        while field[1] == 0xff {
            file.read_exact(&mut field[1..])?;
        }
        match field[1] {
            0xc0 => return Ok(true),
            0xc1..=0xcf if !matches!(field[1], 0xc4 | 0xc8 | 0xcc) => return Ok(false),
            0xd9 | 0xda => return Ok(false),
            _ => {}
        }
        file.read_exact(&mut field)?;
        let length = u16::from_be_bytes(field);
        if length < 2 {
            return Ok(false);
        }
        file.seek(SeekFrom::Current(i64::from(length - 2)))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const SOURCE: &[u8] = include_bytes!("../demos/dogpelier-town-hall.jpg");

    #[test]
    fn baseline_resize_writes_before_input_is_drained() -> Result<()> {
        struct Source<'a> {
            bytes: &'a [u8],
            position: &'a Cell<usize>,
        }
        impl Read for Source<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                let read = self.bytes.read(bytes)?;
                self.position.set(self.position.get() + read);
                Ok(read)
            }
        }
        struct Destination<'a> {
            jpeg: Vec<u8>,
            position: &'a Cell<usize>,
            first_write: Option<usize>,
        }
        impl Write for Destination<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.first_write.get_or_insert(self.position.get());
                self.jpeg.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let position = Cell::new(0);
        let mut input = Source {
            bytes: SOURCE,
            position: &position,
        };
        let mut output = Destination {
            jpeg: Vec::new(),
            position: &position,
            first_write: None,
        };
        assert!(resize(&mut input, &mut output, 320)?);
        assert!(output.first_write.context("Missing output")? < SOURCE.len());
        let resized = image::load_from_memory(&output.jpeg)?;
        assert_eq!((resized.width(), resized.height()), (320, 213));
        Ok(())
    }

    #[test]
    fn progressive_resize_and_lossless_optimization() -> Result<()> {
        let mut progressive = tempfile::tempfile()?;
        let child = Command::new("jpegtran")
            .args([
                "-progressive",
                "-copy",
                "all",
                "demos/dogpelier-town-hall.jpg",
            ])
            .stdout(Stdio::from(progressive.try_clone()?))
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        assert!(child.wait()?.success());
        assert!(!is_baseline(&mut progressive)?);
        progressive.rewind()?;
        let mut output = Vec::new();
        assert!(resize(&mut progressive, &mut output, 320)?);
        assert_eq!(image::load_from_memory(&output)?.width(), 320);
        let mut optimized = optimize(&mut progressive)?;
        assert!(is_baseline(&mut optimized)?);
        optimized.rewind()?;
        output.clear();
        optimized.read_to_end(&mut output)?;
        assert_eq!(
            image::load_from_memory(SOURCE)?.to_rgb8(),
            image::load_from_memory(&output)?.to_rgb8()
        );
        Ok(())
    }
}
