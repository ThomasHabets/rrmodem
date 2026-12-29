//! One output file shared by successive audio graphs.
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use rustradio::Float;
use rustradio::au::Encoding;
use rustradio::block::Block;
use rustradio::blocks::{AuEncode, Tee, WriterSink};
use rustradio::graph::GraphBuildExt;
use rustradio::mtgraph::MTGraph;
use rustradio::stream::ReadStream;

#[derive(Clone)]
pub(super) struct Capture {
    file: Arc<File>,
    path: Arc<Path>,
}

impl Capture {
    pub(super) fn create(path: &Path) -> Result<Self> {
        let file = File::create(path)
            .with_context(|| format!("creating audio capture {}", path.display()))?;
        Ok(Self {
            file: Arc::new(file),
            path: path.into(),
        })
    }

    /// Copy raw mono device samples at `rate` Hz to the AU encoder and
    /// pass the original floating-point samples on to the receiver.
    pub(super) fn tap(
        &self,
        g: &mut MTGraph,
        input: ReadStream<Float>,
        rate: u32,
    ) -> Result<ReadStream<Float>> {
        let (tee, rx, recording) = Tee::new(input)?;
        let rx = rx.with_name("rx/captured-audio");
        let recording = recording.with_name("rx/au-encoder-input");
        let (mut encoder, bytes) = AuEncode::new(recording, Encoding::Pcm16, rate, 1)?;
        // Before the tee runs, the encoder can only emit its AU header.
        // Leave it for the writer on the first session, discard it on reconnect.
        if self
            .file
            .metadata()
            .with_context(|| format!("checking audio capture {}", self.path.display()))?
            .len()
            != 0
        {
            encoder.work()?;
            let header = bytes.read_buf()?;
            let len = header.len();
            header.consume_discard_tags(len);
        }
        g.add(tee);
        g.add(encoder);
        g.add(WriterSink::new(bytes, self.clone()));
        Ok(rx)
    }
}

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.as_ref().write_all(bytes).map_err(|e| {
            io::Error::other(format!(
                "writing audio capture {}: {e}",
                self.path.display()
            ))
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.as_ref().flush()
    }
}

#[cfg(test)]
mod tests {
    use rustradio::blocks::{VectorSink, VectorSource};
    use rustradio::graph::GraphRunner;

    use super::*;

    #[test]
    fn records_across_sessions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("received.au");
        std::fs::write(&path, [42; 100])?;
        let capture = Capture::create(&path)?;
        for samples in [vec![-1.0, 0.0], vec![0.5, 1.0]] {
            let mut g = MTGraph::new();
            let (source, input) = VectorSource::new(samples.clone())?;
            g.add(source);
            let rx = capture.tap(&mut g, input, 44100)?;
            let sink = VectorSink::new(rx, 10);
            let hook = sink.hook();
            g.add(sink);
            g.run()?;
            assert_eq!(hook.data().samples(), samples);
        }
        let mut expected = Vec::from(*b".snd");
        for word in [28, u32::MAX, 3, 44100, 1, 0] {
            expected.extend(word.to_be_bytes());
        }
        for sample in [-32767i16, 0, 16383, 32767] {
            expected.extend(sample.to_be_bytes());
        }
        assert_eq!(std::fs::read(path)?, expected);
        Ok(())
    }

    #[test]
    fn reports_write_destination() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("readonly.au");
        std::fs::write(&path, [])?;
        let mut capture = Capture {
            file: Arc::new(File::open(&path)?),
            path: path.as_path().into(),
        };
        let error = capture.write_all(b"data").unwrap_err();
        assert!(error.to_string().contains(&path.display().to_string()));
        Ok(())
    }

    #[test]
    fn reports_creation_destination() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let error = Capture::create(dir.path())
            .err()
            .expect("cannot create a file over a directory");
        assert!(
            error
                .to_string()
                .contains(&dir.path().display().to_string())
        );
        Ok(())
    }
}
