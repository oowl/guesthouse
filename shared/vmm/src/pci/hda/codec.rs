// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The codec on the HD Audio link: one converter and speaker, and with a microphone one more converter
//! and its input. It has no amplifiers, so the guest's system does the volume itself.

/// A codec's vendor and device, as the guest names the hardware by it.
const VENDOR: u32 = 0x1af4_0022;
const REVISION: u32 = 0x0010_0101;
const SUBSYSTEM: u32 = 0x1af4_0022;

const ROOT: u8 = 0;
const FUNCTION_GROUP: u8 = 1;
const DAC: u8 = 2;
const SPEAKER: u8 = 3;
const ADC: u8 = 4;
const MICROPHONE: u8 = 5;

/// 16-bit samples at 48 kHz, which is what the host's end takes. The guest's system converts the rest.
const PCM_FORMATS: u32 = (1 << 17) | (1 << 6);
const PLAIN_PCM: u32 = 1;
const POWER_STATES: u32 = 0xf;

const WIDGET_STEREO: u32 = 1;
const WIDGET_OWN_FORMAT: u32 = 1 << 4;
const WIDGET_HAS_CONNECTIONS: u32 = 1 << 8;
const WIDGET_INPUT_CONVERTER: u32 = 1 << 20;
const WIDGET_PIN: u32 = 4 << 20;
const PIN_CAN_PLAY: u32 = 1 << 4;
const PIN_CAN_RECORD: u32 = 1 << 5;
/// Built in, with no jack to watch: a speaker and a microphone, each a group of its own.
const SPEAKER_CONFIG: u32 = 0x9017_0110;
const MICROPHONE_CONFIG: u32 = 0x90a7_0120;

/// 48 kHz, 16 bits, stereo, which is what a converter has after a reset.
const FIRST_FORMAT: u16 = 0x0011;

/// Every stream's, in frames a second.
const RATE: u32 = 48_000;

/// How the samples of a stream lie in memory, from the word that a converter and a stream both take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub channels: u16,
}

impl Format {
    /// `None` for what this codec never offered, which a guest may write all the same.
    pub(super) fn of(word: u16) -> Option<Self> {
        let channels = (word & 0xf) + 1;
        (word >> 4 == 1 && channels <= 2).then_some(Self { channels })
    }

    pub(super) fn frame_bytes(self) -> u32 {
        u32::from(self.channels) * 2
    }

    pub(super) fn bytes_per_second(self) -> u64 {
        u64::from(RATE) * u64::from(self.frame_bytes())
    }
}

#[derive(Clone, Copy, Debug)]
struct Converter {
    format: u16,
    /// The stream it takes its samples from or gives them to, in the upper four bits, and the channel.
    stream: u8,
}

impl Converter {
    const NEW: Self = Self { format: FIRST_FORMAT, stream: 0 };

    /// Stream 0 is the link's word for none.
    fn tag(self) -> Option<u8> {
        Some(self.stream >> 4).filter(|tag| *tag != 0)
    }
}

#[derive(Debug)]
pub(super) struct Codec {
    has_microphone: bool,
    power: u8,
    dac: Converter,
    adc: Converter,
    speaker_control: u8,
    microphone_control: u8,
}

impl Codec {
    pub(super) fn new(has_microphone: bool) -> Self {
        Self {
            has_microphone,
            power: 0,
            dac: Converter::NEW,
            adc: Converter::NEW,
            speaker_control: 0x40,
            microphone_control: 0x20,
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self::new(self.has_microphone);
    }

    /// The stream that is heard, if the guest has set one.
    pub(super) fn playing(&self) -> Option<u8> {
        self.dac.tag()
    }

    /// The stream the microphone goes to, if there is one and the guest has set it.
    pub(super) fn recording(&self) -> Option<u8> {
        self.adc.tag().filter(|_| self.has_microphone)
    }

    /// Answers a command of the link, less the codec's address. What isn't there answers 0, as on hardware.
    pub(super) fn command(&mut self, command: u32) -> u32 {
        let node = (command >> 20) as u8;
        // Two commands have 16 bits for their value and four for their name. The others have 8 and 12.
        let short = (command >> 16) & 0xf;
        let (verb, value) = if short == 0x7 || short == 0xf {
            ((command >> 8) & 0xfff, command & 0xff)
        } else {
            (short << 8, command & 0xffff)
        };
        if !self.has(node) {
            return 0;
        }
        match (verb, node) {
            (0xf00, _) => self.parameter(node, value),
            // The one connection of each is the first.
            (0xf02, SPEAKER) if value == 0 => u32::from(DAC),
            (0xf02, ADC) if value == 0 => u32::from(MICROPHONE),
            (0xf05, FUNCTION_GROUP) => u32::from(self.power) << 4 | u32::from(self.power),
            (0x705, FUNCTION_GROUP) => {
                self.power = (value & 0x3) as u8;
                0
            }
            (0xf07, SPEAKER) => self.speaker_control.into(),
            (0x707, SPEAKER) => {
                self.speaker_control = value as u8;
                0
            }
            (0xf07, MICROPHONE) => self.microphone_control.into(),
            (0x707, MICROPHONE) => {
                self.microphone_control = value as u8;
                0
            }
            (0xf1c, SPEAKER) => SPEAKER_CONFIG,
            (0xf1c, MICROPHONE) => MICROPHONE_CONFIG,
            (0xf20, FUNCTION_GROUP) => SUBSYSTEM,
            (0x7ff, FUNCTION_GROUP) => {
                self.reset();
                0
            }
            (_, DAC) => converter_command(&mut self.dac, verb, value),
            (_, ADC) => converter_command(&mut self.adc, verb, value),
            _ => 0,
        }
    }

    fn has(&self, node: u8) -> bool {
        node <= SPEAKER || (self.has_microphone && node <= MICROPHONE)
    }

    fn parameter(&self, node: u8, which: u32) -> u32 {
        let widgets = if self.has_microphone { 4 } else { 2 };
        match (which, node) {
            (0x00, ROOT) => VENDOR,
            (0x02, ROOT) => REVISION,
            (0x04, ROOT) => u32::from(FUNCTION_GROUP) << 16 | 1,
            (0x04, FUNCTION_GROUP) => u32::from(DAC) << 16 | widgets,
            // An audio function group.
            (0x05, FUNCTION_GROUP) => 1,
            (0x09, DAC) => WIDGET_STEREO | WIDGET_OWN_FORMAT,
            (0x09, SPEAKER) => WIDGET_PIN | WIDGET_STEREO | WIDGET_HAS_CONNECTIONS,
            (0x09, ADC) => {
                WIDGET_INPUT_CONVERTER | WIDGET_STEREO | WIDGET_OWN_FORMAT | WIDGET_HAS_CONNECTIONS
            }
            (0x09, MICROPHONE) => WIDGET_PIN | WIDGET_STEREO,
            (0x0a, FUNCTION_GROUP | DAC | ADC) => PCM_FORMATS,
            (0x0b, FUNCTION_GROUP | DAC | ADC) => PLAIN_PCM,
            (0x0c, SPEAKER) => PIN_CAN_PLAY,
            (0x0c, MICROPHONE) => PIN_CAN_RECORD,
            (0x0e, SPEAKER | ADC) => 1,
            (0x0f, FUNCTION_GROUP) => POWER_STATES,
            _ => 0,
        }
    }
}

fn converter_command(converter: &mut Converter, verb: u32, value: u32) -> u32 {
    match verb {
        0xa00 => converter.format.into(),
        0x200 => {
            converter.format = value as u16;
            0
        }
        0xf06 => converter.stream.into(),
        0x706 => {
            converter.stream = value as u8;
            0
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameter(codec: &mut Codec, node: u8, which: u32) -> u32 {
        codec.command(u32::from(node) << 20 | 0xf00 << 8 | which)
    }

    /// Walks the codec as a guest's driver does, and returns the kind of each widget with the widgets it
    /// says it is connected to.
    fn widgets(codec: &mut Codec) -> Vec<(u32, Vec<u32>)> {
        let groups = parameter(codec, ROOT, 0x04);
        assert_eq!(groups, 0x0001_0001);
        assert_eq!(parameter(codec, 1, 0x05), 1);
        let nodes = parameter(codec, 1, 0x04);
        let (first, count) = (nodes >> 16, nodes & 0xff);
        (first..first + count)
            .map(|node| {
                let node = node as u8;
                let kind = parameter(codec, node, 0x09);
                let length = parameter(codec, node, 0x0e);
                assert_eq!(kind & WIDGET_HAS_CONNECTIONS != 0, length != 0, "node {node}");
                let list = codec.command(u32::from(node) << 20 | 0xf02 << 8);
                ((kind >> 20) & 0xf, (0..length).map(|at| (list >> (8 * at)) & 0xff).collect())
            })
            .collect()
    }

    #[test]
    fn a_driver_finds_a_speaker_and_a_microphone_only_when_there_is_one() {
        assert_eq!(widgets(&mut Codec::new(false)), [(0, vec![]), (4, vec![2])]);
        let mut both = Codec::new(true);
        assert_eq!(widgets(&mut both), [(0, vec![]), (4, vec![2]), (1, vec![5]), (4, vec![])]);
        let mut none = Codec::new(false);
        assert_eq!(parameter(&mut none, MICROPHONE, 0x09), 0);
        assert_eq!(none.command(u32::from(ADC) << 20 | 0x706 << 8 | 0x20), 0);
        assert_eq!(none.recording(), None);
    }

    #[test]
    fn a_stream_and_a_format_are_kept_until_a_reset() {
        let mut codec = Codec::new(true);
        assert_eq!((codec.playing(), codec.recording()), (None, None));
        codec.command(0x0027_0610);
        codec.command(0x0022_4011);
        codec.command(0x0047_0620);
        assert_eq!((codec.playing(), codec.recording()), (Some(1), Some(2)));
        assert_eq!(codec.command(0x002a_0000), 0x4011);
        assert_eq!(codec.command(0x002f_0600), 0x10);
        codec.command(0x0017_ff00);
        assert_eq!((codec.playing(), codec.recording()), (None, None));
        assert_eq!(codec.command(0x002a_0000), u32::from(FIRST_FORMAT));
    }

    #[test]
    fn a_format_that_was_never_offered_is_none() {
        assert_eq!(Format::of(0x0011), Some(Format { channels: 2 }));
        assert_eq!(Format::of(0x0010), Some(Format { channels: 1 }));
        // 44.1 kHz, 96 kHz, 24 bits, eight channels, and something that isn't samples.
        for word in [0x4011, 0x0811, 0x0031, 0x0017, 0x8011] {
            assert_eq!(Format::of(word), None, "{word:#x}");
        }
        assert_eq!(Format::of(0x0011).unwrap().bytes_per_second(), 192_000);
    }
}
