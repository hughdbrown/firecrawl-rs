//! OCR behind a trait.
//!
//! [`OcrEngine`] is what the parsers call for image files and image-only PDF pages. Two
//! implementations ship:
//!
//! - [`OcrsEngine`] (feature `ocrs`, default): the pure-Rust `ocrs` engine. Its two ONNX model
//!   files are supplied by the operator; this crate never downloads anything.
//! - [`TesseractEngine`] (feature `tesseract`): runs a locally installed `tesseract` binary
//!   directly (no shell), feeding the image on stdin and reading TSV from stdout, with a
//!   wall-clock limit.
//!
//! [`engine_from_config`] picks one from the `[ocr]` configuration section.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use fc_core::config::OcrConfig;

/// An OCR failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OcrError {
    /// The engine is not usable (missing model files, missing binary, feature not compiled).
    #[error("OCR engine `{engine}` is unavailable: {reason}")]
    Unavailable {
        /// Engine name.
        engine: String,
        /// Why, with what to fix.
        reason: String,
    },
    /// The engine ran and failed.
    #[error("OCR engine `{engine}` failed: {reason}")]
    Failed {
        /// Engine name.
        engine: String,
        /// What went wrong.
        reason: String,
    },
    /// The image handed to the engine is unusable (zero-sized or inconsistent buffer).
    #[error("invalid OCR input image: {0}")]
    InvalidImage(String),
}

/// An 8-bit RGB image, rows top to bottom, 3 bytes per pixel.
#[derive(Clone, Copy)]
pub struct OcrImage<'a> {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 3` bytes.
    pub rgb: &'a [u8],
}

impl fmt::Debug for OcrImage<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl<'a> OcrImage<'a> {
    /// Wrap a buffer, checking that its length matches the dimensions.
    pub fn new(width: u32, height: u32, rgb: &'a [u8]) -> Result<Self, OcrError> {
        let expected = u64::from(width) * u64::from(height) * 3;
        if width == 0 || height == 0 || rgb.len() as u64 != expected {
            return Err(OcrError::InvalidImage(format!(
                "{width}x{height} needs {expected} bytes, got {}",
                rgb.len()
            )));
        }
        Ok(Self { width, height, rgb })
    }
}

/// One recognized line of text.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    /// The line's text.
    pub text: String,
    /// `[x0, y0, x1, y1]` in pixels of the input image, when the engine reports geometry.
    pub bbox: Option<[f32; 4]>,
    /// Recognition confidence in 0-1, when the engine reports one.
    pub confidence: Option<f32>,
}

/// The recognized lines of one image, in reading order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OcrPage {
    /// Lines, top to bottom.
    pub lines: Vec<OcrLine>,
}

/// Text recognition over one image. Implementations must be safe to call from several parser
/// threads at once.
pub trait OcrEngine: Send + Sync + fmt::Debug {
    /// Engine name for logs, errors and warnings (`ocrs`, `tesseract`).
    fn name(&self) -> &'static str;

    /// Recognize the text in `image`.
    fn recognize(&self, image: &OcrImage<'_>) -> Result<OcrPage, OcrError>;
}

/// Build the engine the `[ocr]` section configures.
///
/// - `ocrs` needs `text-detection.onnx` and `text-recognition.onnx` in `ocr.model_dir`. The files
///   are read here; the models are only built when a page actually needs OCR.
/// - `tesseract` needs the `tesseract` cargo feature and the `ocr.tesseract` binary.
///
/// # Errors
/// [`OcrError::Unavailable`] with the reason when the engine cannot be built; callers then run
/// without OCR (documents still parse, image formats report `available: false`).
pub fn engine_from_config(config: &OcrConfig) -> Result<Arc<dyn OcrEngine>, OcrError> {
    match config.engine.as_str() {
        "ocrs" => ocrs_engine(Path::new(&config.model_dir)),
        "tesseract" => tesseract_engine(config),
        other => Err(unknown_engine(other)),
    }
}

/// Whether [`engine_from_config`] would succeed, without reading any model.
///
/// # Errors
/// As [`engine_from_config`].
pub fn probe(config: &OcrConfig) -> Result<(), OcrError> {
    match config.engine.as_str() {
        "ocrs" => probe_ocrs(Path::new(&config.model_dir)),
        "tesseract" => tesseract_engine(config).map(drop),
        other => Err(unknown_engine(other)),
    }
}

fn unknown_engine(name: &str) -> OcrError {
    OcrError::Unavailable {
        engine: name.to_owned(),
        reason: "unknown engine; `[ocr] engine` must be `ocrs` or `tesseract`".into(),
    }
}

#[cfg(feature = "ocrs")]
fn ocrs_engine(model_dir: &Path) -> Result<Arc<dyn OcrEngine>, OcrError> {
    Ok(Arc::new(ocrs_impl::LazyOcrs::read(model_dir)?))
}

#[cfg(feature = "ocrs")]
fn probe_ocrs(model_dir: &Path) -> Result<(), OcrError> {
    ocrs_impl::model_files(model_dir).map(drop)
}

#[cfg(not(feature = "ocrs"))]
fn ocrs_engine(_model_dir: &Path) -> Result<Arc<dyn OcrEngine>, OcrError> {
    probe_ocrs(_model_dir).and(Err(unknown_engine("ocrs")))
}

#[cfg(not(feature = "ocrs"))]
fn probe_ocrs(_model_dir: &Path) -> Result<(), OcrError> {
    Err(OcrError::Unavailable {
        engine: "ocrs".into(),
        reason: "this build was compiled without the `ocrs` feature".into(),
    })
}

#[cfg(feature = "tesseract")]
fn tesseract_engine(config: &OcrConfig) -> Result<Arc<dyn OcrEngine>, OcrError> {
    Ok(Arc::new(
        TesseractEngine::with_binary(config.tesseract.clone().into())?
            .with_languages(&config.languages)?,
    ))
}

#[cfg(not(feature = "tesseract"))]
fn tesseract_engine(_config: &OcrConfig) -> Result<Arc<dyn OcrEngine>, OcrError> {
    Err(OcrError::Unavailable {
        engine: "tesseract".into(),
        reason: "this build was compiled without the `tesseract` feature".into(),
    })
}

#[cfg(feature = "ocrs")]
pub use ocrs_impl::OcrsEngine;

#[cfg(feature = "ocrs")]
mod ocrs_impl {
    use std::fmt;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    use ocrs::{ImageSource, OcrEngineParams, TextItem};

    use super::{OcrEngine, OcrError, OcrImage, OcrLine, OcrPage};

    /// The pure-Rust `ocrs` engine with its detection and recognition models loaded.
    pub struct OcrsEngine {
        engine: ocrs::OcrEngine,
    }

    impl fmt::Debug for OcrsEngine {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("OcrsEngine").finish_non_exhaustive()
        }
    }

    fn unavailable(reason: String) -> OcrError {
        OcrError::Unavailable {
            engine: "ocrs".into(),
            reason,
        }
    }

    fn failed(reason: impl fmt::Display) -> OcrError {
        OcrError::Failed {
            engine: "ocrs".into(),
            reason: reason.to_string(),
        }
    }

    /// The detection and recognition model files in `dir`.
    pub(super) fn model_files(dir: &Path) -> Result<(PathBuf, PathBuf), OcrError> {
        let find = |stem: &str| -> Result<PathBuf, OcrError> {
            let path = dir.join(format!("{stem}.onnx"));
            if path.is_file() {
                Ok(path)
            } else {
                Err(unavailable(format!(
                    "model file {stem}.onnx not found in `ocr.model_dir` ({}); \
                     see docs/features/docs.md for how to get it",
                    dir.display()
                )))
            }
        };
        Ok((find("text-detection")?, find("text-recognition")?))
    }

    impl OcrsEngine {
        /// Build the engine from the two ONNX models.
        pub fn from_models(detection: Vec<u8>, recognition: Vec<u8>) -> Result<Self, OcrError> {
            let load = |bytes: Vec<u8>| {
                rten::Model::load(bytes)
                    .map_err(|e| unavailable(format!("cannot load a model: {e}")))
            };
            let engine = ocrs::OcrEngine::new(OcrEngineParams {
                detection_model: Some(load(detection)?),
                recognition_model: Some(load(recognition)?),
                ..Default::default()
            })
            .map_err(|e| unavailable(format!("cannot initialize the engine: {e}")))?;
            Ok(Self { engine })
        }
    }

    /// The model bytes, built into an engine the first time a page needs OCR.
    ///
    /// Reading happens up front because a resource-limited parser process can open no files later.
    pub(super) struct LazyOcrs {
        models: Mutex<Option<(Vec<u8>, Vec<u8>)>>,
        engine: OnceLock<Result<OcrsEngine, String>>,
    }

    impl fmt::Debug for LazyOcrs {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("LazyOcrs").finish_non_exhaustive()
        }
    }

    impl LazyOcrs {
        pub(super) fn read(dir: &Path) -> Result<Self, OcrError> {
            let (detection, recognition) = model_files(dir)?;
            let read = |path: &Path| {
                std::fs::read(path)
                    .map_err(|e| unavailable(format!("cannot read {}: {e}", path.display())))
            };
            Ok(Self {
                models: Mutex::new(Some((read(&detection)?, read(&recognition)?))),
                engine: OnceLock::new(),
            })
        }
    }

    impl OcrEngine for LazyOcrs {
        fn name(&self) -> &'static str {
            "ocrs"
        }

        fn recognize(&self, image: &OcrImage<'_>) -> Result<OcrPage, OcrError> {
            let engine = self.engine.get_or_init(|| {
                let models = self.models.lock().ok().and_then(|mut m| m.take());
                let (detection, recognition) =
                    models.ok_or_else(|| "the models were not loaded".to_owned())?;
                OcrsEngine::from_models(detection, recognition).map_err(|e| e.to_string())
            });
            match engine {
                Ok(engine) => engine.recognize(image),
                Err(reason) => Err(unavailable(reason.clone())),
            }
        }
    }

    impl OcrEngine for OcrsEngine {
        fn name(&self) -> &'static str {
            "ocrs"
        }

        fn recognize(&self, image: &OcrImage<'_>) -> Result<OcrPage, OcrError> {
            let source = ImageSource::from_bytes(image.rgb, (image.width, image.height))
                .map_err(|e| OcrError::InvalidImage(e.to_string()))?;
            let input = self.engine.prepare_input(source).map_err(failed)?;
            let words = self.engine.detect_words(&input).map_err(failed)?;
            let line_rects = self.engine.find_text_lines(&input, &words);
            let lines = self
                .engine
                .recognize_text(&input, &line_rects)
                .map_err(failed)?;
            let mut page = OcrPage::default();
            for line in lines.into_iter().flatten() {
                let text = line.to_string();
                // Single stray characters are almost always detection noise.
                if text.trim().chars().count() < 2 {
                    continue;
                }
                let bbox = line.chars().iter().fold(None, |acc: Option<[f32; 4]>, c| {
                    let r = c.rect;
                    let (x0, y0, x1, y1) = (
                        r.left() as f32,
                        r.top() as f32,
                        r.right() as f32,
                        r.bottom() as f32,
                    );
                    Some(match acc {
                        None => [x0, y0, x1, y1],
                        Some([a, b, c2, d]) => [a.min(x0), b.min(y0), c2.max(x1), d.max(y1)],
                    })
                });
                page.lines.push(OcrLine {
                    text: text.trim().to_owned(),
                    bbox,
                    // ocrs does not expose a recognition score.
                    confidence: None,
                });
            }
            Ok(page)
        }
    }
}

#[cfg(feature = "tesseract")]
pub use tesseract_impl::TesseractEngine;

#[cfg(feature = "tesseract")]
mod tesseract_impl {
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::{OcrEngine, OcrError, OcrImage, OcrLine, OcrPage};

    /// OCR through a locally installed `tesseract` binary, run as a direct child process.
    #[derive(Debug, Clone)]
    pub struct TesseractEngine {
        binary: PathBuf,
        languages: String,
        timeout: Duration,
    }

    fn unavailable(reason: String) -> OcrError {
        OcrError::Unavailable {
            engine: "tesseract".into(),
            reason,
        }
    }

    fn failed(reason: String) -> OcrError {
        OcrError::Failed {
            engine: "tesseract".into(),
            reason,
        }
    }

    impl TesseractEngine {
        /// Use a specific binary, checking that it runs.
        pub fn with_binary(binary: PathBuf) -> Result<Self, OcrError> {
            let probe = Command::new(&binary)
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            match probe {
                Ok(status) if status.success() => Ok(Self {
                    binary,
                    languages: "eng".into(),
                    timeout: Duration::from_secs(120),
                }),
                Ok(status) => Err(unavailable(format!(
                    "`{} --version` exited with {status}",
                    binary.display()
                ))),
                Err(e) => Err(unavailable(format!(
                    "cannot run `{}`: {e}",
                    binary.display()
                ))),
            }
        }

        /// Tesseract language codes, `+`-joined (default `eng`). Only letters, digits, `_`
        /// and `+` are accepted.
        pub fn with_languages(mut self, languages: &str) -> Result<Self, OcrError> {
            if languages.is_empty()
                || !languages
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '+')
            {
                return Err(unavailable(format!("invalid language list {languages:?}")));
            }
            self.languages = languages.to_owned();
            Ok(self)
        }
    }

    /// Binary PPM (P6): the simplest format tesseract's leptonica reads from stdin.
    fn ppm(image: &OcrImage<'_>) -> Vec<u8> {
        let mut out = format!("P6\n{} {}\n255\n", image.width, image.height).into_bytes();
        out.extend_from_slice(image.rgb);
        out
    }

    impl OcrEngine for TesseractEngine {
        fn name(&self) -> &'static str {
            "tesseract"
        }

        fn recognize(&self, image: &OcrImage<'_>) -> Result<OcrPage, OcrError> {
            let mut child = Command::new(&self.binary)
                .args([
                    "stdin",
                    "stdout",
                    "-l",
                    &self.languages,
                    "--psm",
                    "3",
                    "tsv",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| unavailable(format!("cannot run `{}`: {e}", self.binary.display())))?;
            let input = ppm(image);
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            // Feed and drain on helper threads so a full pipe cannot deadlock the child.
            let writer = std::thread::spawn(move || {
                if let Some(mut stdin) = stdin {
                    let _ = stdin.write_all(&input);
                }
            });
            let reader = std::thread::spawn(move || {
                let mut out = Vec::new();
                if let Some(mut stdout) = stdout {
                    let _ = stdout.read_to_end(&mut out);
                }
                out
            });
            let deadline = Instant::now() + self.timeout;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(failed(format!(
                            "timed out after {} s",
                            self.timeout.as_secs()
                        )));
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Err(e) => return Err(failed(format!("cannot wait for the process: {e}"))),
                }
            };
            let _ = writer.join();
            let output = reader.join().unwrap_or_default();
            if !status.success() {
                return Err(failed(format!("exited with {status}")));
            }
            Ok(parse_tsv(&String::from_utf8_lossy(&output)))
        }
    }

    /// Group tesseract's word rows (level 5) into lines by (block, paragraph, line).
    pub(super) fn parse_tsv(tsv: &str) -> OcrPage {
        /// An unfinished line: (block, paragraph, line) key, accumulated line, confidence
        /// sum, word count.
        type Pending = ((u32, u32, u32), OcrLine, f32, u32);

        let mut page = OcrPage::default();
        let mut current: Option<Pending> = None;
        let flush = |cur: Option<Pending>, page: &mut OcrPage| {
            if let Some((_, mut line, conf_sum, words)) = cur {
                if words > 0 {
                    line.confidence = Some((conf_sum / words as f32 / 100.0).clamp(0.0, 1.0));
                }
                if !line.text.trim().is_empty() {
                    page.lines.push(line);
                }
            }
        };
        for row in tsv.lines().skip(1) {
            let cols: Vec<&str> = row.splitn(12, '\t').collect();
            if cols.len() < 12 || cols[0] != "5" {
                continue;
            }
            let num = |i: usize| cols[i].trim().parse::<f32>().unwrap_or(0.0);
            let key = (num(2) as u32, num(3) as u32, num(4) as u32);
            let (x, y, w, h, conf) = (num(6), num(7), num(8), num(9), num(10));
            let word = cols[11].trim();
            if word.is_empty() || conf < 0.0 {
                continue;
            }
            match &mut current {
                Some((k, line, conf_sum, words)) if *k == key => {
                    line.text.push(' ');
                    line.text.push_str(word);
                    if let Some(b) = line.bbox.as_mut() {
                        *b = [b[0].min(x), b[1].min(y), b[2].max(x + w), b[3].max(y + h)];
                    }
                    *conf_sum += conf;
                    *words += 1;
                }
                _ => {
                    flush(current.take(), &mut page);
                    current = Some((
                        key,
                        OcrLine {
                            text: word.to_owned(),
                            bbox: Some([x, y, x + w, y + h]),
                            confidence: None,
                        },
                        conf,
                        1,
                    ));
                }
            }
        }
        flush(current.take(), &mut page);
        page
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn tsv_words_group_into_lines_with_boxes_and_confidence() {
            let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
                1\t1\t0\t0\t0\t0\t0\t0\t200\t100\t-1\t\n\
                5\t1\t1\t1\t1\t1\t10\t10\t40\t12\t90\tHello\n\
                5\t1\t1\t1\t1\t2\t55\t11\t45\t12\t80\tworld\n\
                5\t1\t1\t1\t2\t1\t10\t30\t30\t12\t70\tNext\n";
            let page = parse_tsv(tsv);
            assert_eq!(page.lines.len(), 2);
            assert_eq!(page.lines[0].text, "Hello world");
            assert_eq!(page.lines[0].bbox, Some([10.0, 10.0, 100.0, 23.0]));
            assert_eq!(page.lines[0].confidence, Some(0.85));
            assert_eq!(page.lines[1].text, "Next");
        }

        #[test]
        fn language_list_is_validated() {
            let engine = TesseractEngine {
                binary: "tesseract".into(),
                languages: "eng".into(),
                timeout: Duration::from_secs(1),
            };
            assert!(engine.clone().with_languages("eng+deu").is_ok());
            assert!(engine.clone().with_languages("eng; rm -rf /").is_err());
            assert!(engine.with_languages("").is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_buffer_must_match_dimensions() {
        assert!(OcrImage::new(2, 2, &[0; 12]).is_ok());
        assert!(OcrImage::new(2, 2, &[0; 11]).is_err());
        assert!(OcrImage::new(0, 2, &[]).is_err());
    }

    #[test]
    fn unknown_or_unconfigured_engines_are_unavailable_not_panics() {
        for config in [
            OcrConfig {
                engine: "magic".into(),
                ..OcrConfig::default()
            },
            OcrConfig {
                model_dir: "/nonexistent/ocrs-models".into(),
                ..OcrConfig::default()
            },
            OcrConfig {
                engine: "tesseract".into(),
                tesseract: "/nonexistent/tesseract".into(),
                ..OcrConfig::default()
            },
        ] {
            for result in [engine_from_config(&config).map(drop), probe(&config)] {
                assert!(
                    matches!(result, Err(OcrError::Unavailable { .. })),
                    "{config:?}"
                );
            }
        }
    }
}
