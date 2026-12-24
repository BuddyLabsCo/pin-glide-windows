use std::io::{self, BufRead, BufReader, Cursor, Read, Write};

pub struct RequestStream<S> {
    stream: BufReader<S>,
    line: Cursor<Vec<u8>>,
}

impl<S: Read> RequestStream<S> {
    pub fn new(stream: S) -> io::Result<Self> {
        let mut stream = BufReader::new(stream);
        let mut line = Vec::new();
        if stream.read_until(b'\n', &mut line)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(Self {
            stream,
            line: Cursor::new(line),
        })
    }

    pub fn is_pairing_snapshot(&self) -> bool {
        self.line.get_ref() == b"GET /v2/receiver/pairings HTTP/1.1\r\n"
    }
}

impl<S: Read> Read for RequestStream<S> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        (&mut self.line).chain(&mut self.stream).read(bytes)
    }
}

impl<S: Write> Write for RequestStream<S> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.get_mut().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.get_mut().flush()
    }
}
