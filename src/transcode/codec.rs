//! Звуковой файл → MP3 с постоянным битрейтом: декодер Symphonia, кодировщик LAME.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use mp3lame_encoder::{
    Bitrate, Builder, Encoder, FlushNoGap, InterleavedPcm, Mode, MonoPcm, Quality, VbrMode,
};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{
    CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_NULL, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_S16BE,
    CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S24BE, CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S32LE,
    CodecType, Decoder, DecoderOptions,
};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Битрейты MP3 (кбит/с), которые умеет `mp3lame-encoder`, по возрастанию (56 в нём нет).
pub const BITRATES: [u32; 13] = [32, 40, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];

/// Битрейт оригинала → ближайший допустимый не ниже; больше 320 — 320.
pub fn snap_up(kbps: u32) -> u32 {
    BITRATES
        .iter()
        .copied()
        .find(|&b| b >= kbps)
        .unwrap_or(BITRATES[BITRATES.len() - 1])
}

/// Запрошенный битрейт → ближайший допустимый не выше; меньше 32 — 32.
pub fn snap(kbps: u32) -> u32 {
    BITRATES
        .iter()
        .rev()
        .copied()
        .find(|&b| b <= kbps)
        .unwrap_or(BITRATES[0])
}

fn bitrate(kbps: u32) -> Bitrate {
    match snap(kbps) {
        32 => Bitrate::Kbps32,
        40 => Bitrate::Kbps40,
        48 => Bitrate::Kbps48,
        64 => Bitrate::Kbps64,
        80 => Bitrate::Kbps80,
        96 => Bitrate::Kbps96,
        112 => Bitrate::Kbps112,
        128 => Bitrate::Kbps128,
        160 => Bitrate::Kbps160,
        192 => Bitrate::Kbps192,
        224 => Bitrate::Kbps224,
        256 => Bitrate::Kbps256,
        _ => Bitrate::Kbps320,
    }
}

/// Открытый файл, у которого уже прочитан первый звук: значит, он декодируется.
pub struct Prepared {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track: u32,
    encoder: Encoder,
    channels: usize,
    /// Отсчёты первого пакета, ещё не отданные кодировщику (с чередованием каналов, f32).
    pending: Vec<f32>,
    /// Размер будущего MP3, если он известен заранее (см. [`expected_len`]).
    expected: Option<u64>,
}

/// Кодеки, у которых число отсчётов в заголовке точное: по нему размер MP3 известен заранее.
const EXACT_LENGTH: &[CodecType] = &[
    CODEC_TYPE_FLAC,
    CODEC_TYPE_ALAC,
    CODEC_TYPE_PCM_S16LE,
    CODEC_TYPE_PCM_S24LE,
    CODEC_TYPE_PCM_S32LE,
    CODEC_TYPE_PCM_F32LE,
    CODEC_TYPE_PCM_S16BE,
    CODEC_TYPE_PCM_S24BE,
];

/// Размер MP3 с постоянным битрейтом для `samples` отсчётов на частоте `rate`: в секунду ровно
/// `kbps × 125` байт, плюс запас на кадры задержки и дописки кодировщика (0,15 с). Готовый
/// файл дополняется нулями до этого размера: проигрыватели нули после кадров пропускают.
pub fn expected_len(samples: u64, rate: u32, kbps: u32) -> u64 {
    let per_second = u128::from(snap(kbps)) * 125;
    let sound = u128::from(samples) * per_second / u128::from(rate.max(1));
    (sound + (per_second * 15).div_ceil(100)) as u64
}

impl Prepared {
    /// Открыть файл и подготовить сжатие в `kbps`. Ошибка — если файл не декодируется.
    pub fn open(path: &Path, kbps: u32) -> Result<Self> {
        let file = std::fs::File::open(path)
            .with_context(|| format!("не открывается {}", path.display()))?;
        let stream = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                stream,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .context("формат не распознан")?;
        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| anyhow!("в файле нет звуковой дорожки"))?;
        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .context("кодек не поддерживается")?;
        let expected = (EXACT_LENGTH.contains(&track.codec_params.codec))
            .then_some(())
            .and(
                track
                    .codec_params
                    .n_frames
                    .zip(track.codec_params.sample_rate),
            )
            // Ниже 32 кГц LAME пишет MPEG-2, где битрейт не выше 160: обещанный размер
            // оказался бы вдвое больше настоящего. Такие файлы идут по-старому, без размера.
            .filter(|&(n, r)| n > 0 && r >= 32_000)
            .map(|(n, r)| expected_len(n, r, kbps));
        let track = track.id;
        let mut source = Source {
            format,
            decoder,
            track,
        };
        let Some((rate, channels, first)) = source.next()? else {
            bail!("в файле нет звука");
        };
        let mut builder = Builder::new().ok_or_else(|| anyhow!("LAME не запустился"))?;
        let lame = |e: mp3lame_encoder::BuildError| anyhow!("LAME: {e}");
        builder.set_sample_rate(rate).map_err(lame)?;
        builder
            .set_num_channels(if channels == 1 { 1 } else { 2 })
            .map_err(lame)?;
        builder
            .set_mode(if channels == 1 {
                Mode::Mono
            } else {
                Mode::JointStereo
            })
            .map_err(lame)?;
        builder.set_vbr_mode(VbrMode::Off).map_err(lame)?;
        builder.set_brate(bitrate(kbps)).map_err(lame)?;
        builder.set_quality(Quality::VeryNice).map_err(lame)?;
        builder.set_to_write_vbr_tag(false).map_err(lame)?;
        let encoder = builder.build().map_err(lame)?;
        let Source {
            format,
            decoder,
            track,
        } = source;
        Ok(Self {
            format,
            decoder,
            track,
            encoder,
            channels,
            pending: first,
            expected,
        })
    }

    /// Размер будущего MP3, если он известен заранее.
    pub fn expected_len(&self) -> Option<u64> {
        self.expected
    }

    /// Сжать весь файл, отдавая куски MP3 в `sink` по мере готовности.
    pub fn run(self, sink: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let Prepared {
            format,
            decoder,
            track,
            mut encoder,
            channels,
            pending,
            ..
        } = self;
        let mut source = Source {
            format,
            decoder,
            track,
        };
        let mut out = Vec::new();
        let mut stereo = Vec::new();
        let mut samples = pending;
        loop {
            let frames = samples.len() / channels;
            out.clear();
            out.reserve(mp3lame_encoder::max_required_buffer_size(frames));
            let encoded = if channels == 1 {
                encoder.encode_to_vec(MonoPcm(&samples[..]), &mut out)
            } else if channels == 2 {
                encoder.encode_to_vec(InterleavedPcm(&samples[..]), &mut out)
            } else {
                // Больше двух каналов — первые два.
                stereo.clear();
                for frame in samples.chunks_exact(channels) {
                    stereo.extend_from_slice(&frame[..2]);
                }
                encoder.encode_to_vec(InterleavedPcm(&stereo[..]), &mut out)
            };
            encoded.map_err(|e| anyhow!("LAME: {e}"))?;
            if !out.is_empty() {
                sink(&out)?;
            }
            match source.next()? {
                Some((_, now, next)) if now == channels => samples = next,
                Some(_) => bail!("число каналов поменялось посреди файла"),
                None => break,
            }
        }
        out.clear();
        out.reserve(7200);
        encoder
            .flush_to_vec::<FlushNoGap>(&mut out)
            .map_err(|e| anyhow!("LAME: {e}"))?;
        if !out.is_empty() {
            sink(&out)?;
        }
        Ok(())
    }
}

struct Source {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track: u32,
}

impl Source {
    /// Следующая порция звука: частота, число каналов и отсчёты; `None` — файл кончился.
    fn next(&mut self) -> Result<Option<(u32, usize, Vec<f32>)>> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(None);
                }
                Err(SymphoniaError::ResetRequired) => return Ok(None),
                Err(e) => return Err(anyhow!("чтение файла: {e}")),
            };
            if packet.track_id() != self.track {
                continue;
            }
            let decoded = match self.decoder.decode(&packet) {
                Ok(decoded) => decoded,
                // Битый пакет пропускается, как это делают плееры.
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(e) => return Err(anyhow!("декодирование: {e}")),
            };
            if decoded.frames() == 0 {
                continue;
            }
            let spec = *decoded.spec();
            let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
            buffer.copy_interleaved_ref(decoded);
            return Ok(Some((
                spec.rate,
                spec.channels.count(),
                buffer.samples().to_vec(),
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::snap;

    #[test]
    fn bitrates_snap_down() {
        assert_eq!(snap(320), 320);
        assert_eq!(snap(1000), 320);
        assert_eq!(snap(300), 256);
        assert_eq!(snap(128), 128);
        assert_eq!(snap(127), 112);
        assert_eq!(snap(10), 32);
    }
}
