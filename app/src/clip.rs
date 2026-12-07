use capture_system_or_process_audio::{ByteOrder, SampleType, Slice};
use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
// Reserve space for ds64 so long recordings can become RF64 in place.
const PCM_OFFSET: u64 = 80;

fn pcm16(sample: &[u8], float: bool) -> i16 {
    if float {
        let value = f32::from_le_bytes(sample.try_into().unwrap());
        (value.clamp(-1., 1.) * 32767.) as i16
    } else if sample.len() == 1 {
        // 8-bit WAV samples are unsigned; wider PCM is signed little-endian.
        (i16::from(sample[0]) - 128) << 8
    } else {
        let high = sample.len() - 2;
        i16::from_le_bytes([sample[high], sample[high + 1]])
    }
}

#[derive(Clone, Copy, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackQuality {
    #[default]
    Native,
    Fullband,
    Speech,
}

pub struct Clip {
    file: File,
    path: PathBuf,
    format: Option<(u32, u16)>,
    quality: PlaybackQuality,
    speech_phase: u32,
    speech_sum: i64,
    speech_count: u32,
    frames: u64,
    pub has_audio: bool,
    player: Player,
}

impl Clip {
    pub fn format(&self) -> Option<(u32, u16)> {
        self.format
    }
    pub fn bitrate(&self) -> u64 {
        self.format.map_or(0, |(rate, channels)| {
            u64::from(rate) * u64::from(channels) * 16
        })
    }
    pub fn samples(&self) -> u64 {
        self.format.map_or(0, |(rate, _)| {
            (self.frames * crate::protocol::RATE as u64).div_ceil(rate.into())
        })
    }

    #[cfg(feature = "direct-transcription")]
    pub fn live_reader(
        &self,
        base: u64,
        size: usize,
        stopped: bool,
        limit: Option<u64>,
    ) -> Result<Option<TrackReader>, &'static str> {
        let available = self
            .samples()
            .min(limit.unwrap_or(u64::MAX))
            .saturating_sub(base);
        if available == 0 || (!stopped && available < size as u64) {
            return Ok(None);
        }
        let Some(mut reader) = self.reader()? else {
            return Ok(None);
        };
        if let Some(limit) = limit {
            reader.frames = reader
                .frames
                .min(limit * reader.rate / crate::protocol::RATE as u64);
        }
        reader.produced = base;
        reader.consumed = base * reader.rate / crate::protocol::RATE as u64;
        reader
            .file
            .seek(SeekFrom::Start(
                PCM_OFFSET + reader.consumed * u64::from(reader.channels) * 2,
            ))
            .map_err(|_| "Cannot seek to live audio")?;
        Ok(Some(reader))
    }
    pub fn reader(&self) -> Result<Option<TrackReader>, &'static str> {
        let Some((rate, channels)) = self.format.filter(|_| self.has_audio) else {
            return Ok(None);
        };
        let mut file = File::open(&self.path).map_err(|_| "Cannot read the recording")?;
        file.seek(SeekFrom::Start(PCM_OFFSET))
            .map_err(|_| "Cannot locate recording data")?;
        Ok(Some(TrackReader {
            file: BufReader::new(file),
            width: 2,
            float: false,
            rate: u64::from(rate),
            channels,
            frames: self.frames,
            consumed: 0,
            produced: 0,
            last: 0,
        }))
    }
    fn new(dir: &Path, name: &str, quality: PlaybackQuality) -> Result<Self, String> {
        let path = dir.join(name);
        let file = tempfile::NamedTempFile::new_in(dir)
            .and_then(|f| f.persist_noclobber(&path).map_err(|e| e.error))
            .map_err(|_| "Cannot create the autosaved WAV file.")?;
        Ok(Self {
            file,
            path,
            format: None,
            quality,
            speech_phase: 0,
            speech_sum: 0,
            speech_count: 0,
            frames: 0,
            has_audio: false,
            player: Player::default(),
        })
    }

    fn write_samples(&mut self, chunk: &Slice, start: Duration) -> io::Result<()> {
        let format = chunk.block.format();
        let input_rate = format.rate();
        if self.quality == PlaybackQuality::Fullband && input_rate < 44_100 {
            return Err(io::Error::other(format!(
                "Playback is delivering {} Hz; high quality requires at least 44.1 kHz. Choose the built-in or a USB microphone instead of the headset microphone, or select Native playback quality.",
                input_rate
            )));
        }
        let speech = self.quality == PlaybackQuality::Speech;
        let (rate, channels) = if speech {
            (input_rate.min(16_000), 1)
        } else {
            (input_rate, format.channels())
        };
        if self.format.is_some_and(|f| f != (rate, channels)) {
            return Err(io::Error::other(
                "Source format changed. Start a new recording.",
            ));
        }
        if format.order() != ByteOrder::Little {
            return Err(io::Error::other("Unsupported source byte order."));
        }
        if self.format.is_none() {
            self.file.seek(SeekFrom::Start(PCM_OFFSET))?;
            self.format = Some((rate, channels));
        }
        // Leave silence for a late or interrupted track, ignoring normal callback jitter.
        let expected = (start.as_secs_f64() * f64::from(rate)) as u64;
        if expected > self.frames + u64::from(rate) / 20 {
            self.file.seek(SeekFrom::Current(
                ((expected - self.frames) * u64::from(channels) * 2) as i64,
            ))?;
            self.frames = expected;
            self.speech_phase = 0;
            self.speech_sum = 0;
            self.speech_count = 0;
        }
        let width = format.bytes_per_frame() / usize::from(format.channels());
        let mut pcm = Vec::with_capacity(chunk.bytes().len() / width * 2);
        let float = format.sample() == SampleType::F32;
        if speech {
            for frame in chunk.bytes().chunks_exact(format.bytes_per_frame()) {
                self.speech_sum += frame
                    .chunks_exact(width)
                    .map(|s| i64::from(pcm16(s, float)))
                    .sum::<i64>();
                self.speech_count += u32::from(format.channels());
                self.speech_phase += rate;
                if self.speech_phase >= input_rate {
                    let mono = (self.speech_sum / i64::from(self.speech_count)) as i16;
                    pcm.extend(mono.to_le_bytes());
                    self.speech_phase -= input_rate;
                    self.speech_count = 0;
                    self.speech_sum = 0;
                }
            }
        } else {
            for s in chunk.bytes().chunks_exact(width) {
                pcm.extend(pcm16(s, float).to_le_bytes());
            }
        }
        self.file.write_all(&pcm)?;
        self.frames += pcm.len() as u64 / (u64::from(channels) * 2);
        self.has_audio |= !pcm.is_empty();
        Ok(())
    }

    fn write_header(&mut self) -> io::Result<()> {
        let Some((rate, channels)) = self.format else {
            return Ok(());
        };
        let size = self.frames * u64::from(channels) * 2;
        self.file.rewind()?;
        self.file
            .write_all(&wav_header(rate, channels, self.frames))?;
        self.file.seek(SeekFrom::Start(PCM_OFFSET + size))?;
        Ok(())
    }

    pub fn playing(&mut self) -> bool {
        self.player.playing()
    }
}

fn wav_header(rate: u32, channels: u16, frames: u64) -> Vec<u8> {
    let size = frames * u64::from(channels) * 2;
    let riff_size = size + PCM_OFFSET - 8;
    let large = riff_size > u64::from(u32::MAX);
    let mut header = Vec::with_capacity(PCM_OFFSET as usize);
    header.extend(if large { b"RF64" } else { b"RIFF" });
    header.extend(if large { u32::MAX } else { riff_size as u32 }.to_le_bytes());
    header.extend(b"WAVE");
    header.extend(if large { b"ds64" } else { b"JUNK" });
    header.extend(28u32.to_le_bytes());
    header.extend(riff_size.to_le_bytes());
    header.extend(size.to_le_bytes());
    header.extend(frames.to_le_bytes());
    header.extend(0u32.to_le_bytes());
    header.extend(b"fmt ");
    header.extend(16u32.to_le_bytes());
    header.extend(1u16.to_le_bytes());
    header.extend(channels.to_le_bytes());
    header.extend(rate.to_le_bytes());
    header.extend((rate * u32::from(channels) * 2).to_le_bytes());
    header.extend((channels * 2).to_le_bytes());
    header.extend(16u16.to_le_bytes());
    header.extend(b"data");
    header.extend(if large { u32::MAX } else { size as u32 }.to_le_bytes());
    header
}

#[derive(Default)]
pub struct Player(Option<Child>);

impl Player {
    pub fn play(&mut self, path: &Path) -> Result<(), String> {
        self.stop();
        #[cfg(target_os = "windows")]
        let mut command =
            {
                use std::os::windows::process::CommandExt;
                let mut cmd = Command::new("powershell.exe");
                cmd.creation_flags(0x08000000)
                .env("NEURWERK_RECORD_WAV", path)
                .args([
                    "-NoProfile", "-NonInteractive", "-Command",
                    "(New-Object System.Media.SoundPlayer($env:NEURWERK_RECORD_WAV)).PlaySync()",
                ]);
                cmd
            };
        #[cfg(not(target_os = "windows"))]
        let mut command = {
            let mut cmd = Command::new("/usr/bin/afplay");
            cmd.arg(path);
            cmd
        };
        self.0 = Some(
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| "Could not open the audio player.")?,
        );
        Ok(())
    }
    pub fn playing(&mut self) -> bool {
        self.0
            .as_mut()
            .is_some_and(|p| matches!(p.try_wait(), Ok(None)))
    }
    pub fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct TrackReader {
    file: BufReader<std::fs::File>,
    width: usize,
    float: bool,
    rate: u64,
    channels: u16,
    frames: u64,
    consumed: u64,
    produced: u64,
    last: i16,
}

impl TrackReader {
    pub fn saved(path: &Path) -> Result<Self, &'static str> {
        let mut file = File::open(path).map_err(|_| "Cannot open the saved recording.")?;
        let invalid = "Invalid or unsupported WAV file.";
        let length = file.metadata().map_err(|_| invalid)?.len();
        let mut header = [0; 12];
        file.read_exact(&mut header).map_err(|_| invalid)?;
        if !matches!(&header[..4], b"RIFF" | b"RF64") || &header[8..] != b"WAVE" {
            return Err(invalid);
        }
        let mut format = None;
        let mut large_size = None;
        let mut offset = 12;
        let (rate, channels, width, float, frames) = loop {
            let mut chunk = [0; 8];
            file.read_exact(&mut chunk).map_err(|_| invalid)?;
            offset += 8;
            let mut size = u64::from(u32::from_le_bytes(chunk[4..].try_into().unwrap()));
            if &chunk[..4] == b"data" && size == u64::from(u32::MAX) {
                size = large_size.ok_or(invalid)?;
            }
            if size > length.saturating_sub(offset) {
                return Err(invalid);
            }
            match &chunk[..4] {
                b"ds64" if &header[..4] == b"RF64" && size >= 28 => {
                    let mut data = [0; 16];
                    file.read_exact(&mut data).map_err(|_| invalid)?;
                    large_size = Some(u64::from_le_bytes(data[8..].try_into().unwrap()));
                }
                b"fmt " if size >= 16 => {
                    let mut fmt = [0; 40];
                    let count = size.min(40) as usize;
                    file.read_exact(&mut fmt[..count]).map_err(|_| invalid)?;
                    let mut tag = u16::from_le_bytes([fmt[0], fmt[1]]);
                    if tag == 0xfffe
                        && count == 40
                        && fmt[26..40] == [0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]
                    {
                        tag = u16::from_le_bytes([fmt[24], fmt[25]]);
                    }
                    let channels = u16::from_le_bytes([fmt[2], fmt[3]]);
                    let rate = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
                    let bits = u16::from_le_bytes([fmt[14], fmt[15]]);
                    let width = bits / 8;
                    if !matches!((tag, bits), (1, 8 | 16 | 24 | 32) | (3, 32))
                        || !(1..=64).contains(&channels)
                        || !(1..=768000).contains(&rate)
                        || u16::from_le_bytes([fmt[12], fmt[13]]) != channels * width
                    {
                        return Err(invalid);
                    }
                    format = Some((rate, channels, width, tag == 3));
                }
                b"data" => {
                    let (rate, channels, width, float) = format.ok_or(invalid)?;
                    let stride = u64::from(channels * width);
                    if size % stride != 0 {
                        return Err(invalid);
                    }
                    break (rate, channels, usize::from(width), float, size / stride);
                }
                _ => {}
            }
            offset += size + (size % 2);
            file.seek(SeekFrom::Start(offset)).map_err(|_| invalid)?;
        };
        Ok(Self {
            file: BufReader::new(file),
            rate: rate.into(),
            channels,
            frames,
            width,
            float,
            consumed: 0,
            produced: 0,
            last: 0,
        })
    }

    pub fn duration_seconds(&self) -> f64 {
        self.frames as f64 / self.rate as f64
    }
    pub fn read_samples(&mut self, size: usize) -> Result<Vec<u8>, &'static str> {
        self.read_at_rate(size, crate::protocol::RATE as u64)
    }

    fn read_at_rate(&mut self, size: usize, output_rate: u64) -> Result<Vec<u8>, &'static str> {
        let mut pcm = Vec::with_capacity(size * 2);
        let mut frame = vec![0u8; usize::from(self.channels) * self.width];
        let output_frames = (self.frames * output_rate).div_ceil(self.rate);
        while self.produced < output_frames && pcm.len() < size * 2 {
            let until = ((self.produced + 1) * self.rate / output_rate).min(self.frames);
            let mut sum = 0i64;
            let mut count = 0i64;
            while self.consumed < until {
                self.file
                    .read_exact(&mut frame)
                    .map_err(|_| "Recording data is incomplete")?;
                sum += frame
                    .chunks_exact(self.width)
                    .map(|sample| i64::from(pcm16(sample, self.float)))
                    .sum::<i64>();
                count += i64::from(self.channels);
                self.consumed += 1;
            }
            if count != 0 {
                self.last = (sum / count) as i16;
            }
            pcm.extend(self.last.to_le_bytes());
            self.produced += 1;
        }
        Ok(pcm)
    }
}

fn mix_dimensions(mic: &TrackReader, playback: &TrackReader) -> (u64, u64) {
    let rate = mic.rate.max(playback.rate);
    let frames = (mic.frames * rate)
        .div_ceil(mic.rate)
        .max((playback.frames * rate).div_ceil(playback.rate));
    (rate, frames)
}

pub fn mix_size(mic: &TrackReader, playback: &TrackReader) -> u64 {
    let (_, frames) = mix_dimensions(mic, playback);
    PCM_OFFSET + frames * 2
}

pub fn write_mix(output: &mut File, mic: &Path, playback: &Path) -> Result<(), &'static str> {
    let mut mic = TrackReader::saved(mic)?;
    let mut playback = TrackReader::saved(playback)?;
    let (rate, frames) = mix_dimensions(&mic, &playback);
    output
        .write_all(&wav_header(rate as u32, 1, frames))
        .map_err(|_| "Cannot write combined WAV.")?;
    loop {
        let a = mic.read_at_rate(8192, rate)?;
        let b = playback.read_at_rate(8192, rate)?;
        let len = a.len().max(b.len());
        if len == 0 {
            return Ok(());
        }
        let mut mixed = Vec::with_capacity(len);
        for offset in (0..len).step_by(2) {
            let sample = |pcm: &[u8]| {
                pcm.get(offset..offset + 2)
                    .map_or(0, |v| i32::from(i16::from_le_bytes([v[0], v[1]])))
            };
            mixed.extend((((sample(&a) + sample(&b)) / 2) as i16).to_le_bytes());
        }
        output
            .write_all(&mixed)
            .map_err(|_| "Cannot write combined WAV.")?;
    }
}

impl Drop for Clip {
    fn drop(&mut self) {
        self.player.stop();
        if !self.has_audio {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub struct Recording {
    #[cfg(feature = "direct-transcription")]
    pub live_language: Option<String>,
    #[cfg(feature = "direct-transcription")]
    pub live_limit: Option<[u64; 2]>,
    #[cfg(feature = "direct-transcription")]
    pub created: Instant,
    pub tracks: [Clip; 2],
    pub error: Option<String>,
    pub started: Option<Instant>,
    elapsed: Duration,
}

impl Recording {
    pub fn duration(&self) -> Duration {
        self.elapsed + self.started.map_or(Duration::ZERO, |start| start.elapsed())
    }
    pub fn new_name() -> Result<String, String> {
        let suffix = getrandom::u64().map_err(|_| "Cannot name recording.")?;
        Ok(format!(
            "Meeting {}-{suffix:016x}",
            chrono::Local::now().format("%Y-%m-%d %H-%M-%S")
        ))
    }
    pub fn new(dir: &Path, playback_quality: PlaybackQuality) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|_| "Cannot create the recordings folder.")?;
        let name = Self::new_name()?;
        Ok(Self {
            #[cfg(feature = "direct-transcription")]
            live_language: None,
            #[cfg(feature = "direct-transcription")]
            live_limit: None,
            #[cfg(feature = "direct-transcription")]
            created: Instant::now(),
            tracks: [
                Clip::new(dir, &format!("{name} Mic.wav"), PlaybackQuality::Native)?,
                Clip::new(dir, &format!("{name} Playback.wav"), playback_quality)?,
            ],
            error: None,
            started: Some(Instant::now()),
            elapsed: Duration::ZERO,
        })
    }

    pub fn pause(&mut self) {
        if let Some(started) = self.started.take() {
            self.elapsed += started.elapsed();
        }
        for track in &mut self.tracks {
            track.player.stop();
        }
    }

    pub fn resume(&mut self) -> Result<(), String> {
        if self.error.is_some() {
            return Err("Cannot resume an interrupted recording.".into());
        }
        self.started = Some(Instant::now());
        Ok(())
    }

    pub fn append(&mut self, index: usize, chunks: &[Slice]) {
        let Some(started) = self.started else {
            return;
        };
        let chunk_duration = |c: &Slice| {
            Duration::from_secs_f64(c.frames as f64 / f64::from(c.block.format().rate()))
        };
        let duration: Duration = chunks.iter().map(chunk_duration).sum();
        let mut position = (self.elapsed + started.elapsed()).saturating_sub(duration);
        for chunk in chunks {
            if let Err(e) = self.tracks[index].write_samples(chunk, position) {
                self.error = Some(format!("Recording interrupted: {e}"));
                self.pause();
                return;
            }
            position += chunk_duration(chunk);
        }
        if let Err(e) = self.tracks[index].write_header() {
            self.error = Some(format!("Cannot update autosaved WAV: {e}"));
            self.pause();
        }
    }

    pub fn play(&mut self) -> Result<(), String> {
        if !self.tracks.iter().any(|t| t.has_audio) {
            return Err("No recorded audio.".into());
        }
        for track in &mut self.tracks {
            if track.has_audio
                && let Err(e) = track.player.play(&track.path)
            {
                self.pause();
                return Err(e);
            }
        }
        Ok(())
    }
}
