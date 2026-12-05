use crate::{Frame, MediaError, PcmFramer, MAX_SAMPLES};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Open,
    IncomingMuted,
    OutgoingMuted,
    Closed,
}

impl Gate {
    const fn receives(self) -> bool {
        match self {
            Self::Open | Self::OutgoingMuted => true,
            Self::IncomingMuted | Self::Closed => false,
        }
    }
    const fn sends(self) -> bool {
        match self {
            Self::Open | Self::IncomingMuted => true,
            Self::OutgoingMuted | Self::Closed => false,
        }
    }
}

struct Input {
    bridge: Option<u64>,
    frames: PcmFramer,
    mix_rate: u32,
    gate: Gate,
    generated_audio_gate: Gate,
}

struct BridgeSum {
    id: u64,
    rate: u32,
    samples: [i32; MAX_SAMPLES],
}

pub struct Mixer<K> {
    capacity: usize,
    inputs: BTreeMap<K, Input>,
    // A tick reuses this storage, so a steady set of members allocates nothing.
    heard: Vec<Option<Frame>>,
    sums: Vec<BridgeSum>,
    order: Vec<usize>,
    mixed: MixedAudio<K>,
    // The frame passes of the last tick, which a test bounds by the member count.
    #[cfg(test)]
    passes: usize,
}

pub struct MixedAudio<K> {
    pub channels: Vec<(K, Frame)>,
    pub bridges: Vec<(u64, Frame)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioTarget<K> {
    Channel(K),
    Bridge(u64),
}

impl<K: Ord + Clone> Mixer<K> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.min(64),
            inputs: BTreeMap::new(),
            heard: Vec::new(),
            sums: Vec::new(),
            order: Vec::new(),
            mixed: MixedAudio {
                channels: Vec::new(),
                bridges: Vec::new(),
            },
            #[cfg(test)]
            passes: 0,
        }
    }

    pub fn insert(&mut self, key: K) -> Result<(), MediaError> {
        self.insert_at_rate(key, 48000)
    }

    pub fn insert_at_rate(&mut self, key: K, rate: u32) -> Result<(), MediaError> {
        let index = match self
            .mixed
            .channels
            .binary_search_by(|(member, _)| member.cmp(&key))
        {
            Ok(_) => return Err(MediaError::InvalidRoute),
            Err(index) => index,
        };
        if self.inputs.len() >= self.capacity {
            return Err(MediaError::Capacity);
        }
        let frames = PcmFramer::with_capacity(rate, 3)?;
        let silence = Frame::new(&[0], rate)?;
        self.mixed.channels.insert(index, (key.clone(), silence));
        self.inputs.insert(
            key,
            Input {
                bridge: None,
                frames,
                mix_rate: rate,
                gate: Gate::Open,
                generated_audio_gate: Gate::Open,
            },
        );
        Ok(())
    }

    pub fn remove(&mut self, key: &K) -> bool {
        let Some(input) = self.inputs.remove(key) else {
            return false;
        };
        self.mixed.channels.retain(|(member, _)| member != key);
        if let Some(bridge) = input.bridge {
            self.update_rate(bridge);
        }
        true
    }

    fn update_rate(&mut self, bridge: u64) {
        let members = |input: &&Input| input.bridge == Some(bridge);
        if let Some(rate) = self
            .inputs
            .values()
            .filter(members)
            .map(|input| input.frames.rate())
            .max()
        {
            for input in self
                .inputs
                .values_mut()
                .filter(|input| input.bridge == Some(bridge))
            {
                input.mix_rate = rate;
            }
        }
    }

    pub fn bridge_for(&self, key: &K) -> Option<u64> {
        self.inputs.get(key).and_then(|input| input.bridge)
    }

    pub fn bridge(&mut self, id: u64, members: &[K]) -> Result<(), MediaError> {
        if members.len() > self.capacity
            || members.iter().collect::<BTreeSet<_>>().len() != members.len()
        {
            return Err(MediaError::InvalidRoute);
        }
        for key in members {
            let input = self.inputs.get(key).ok_or(MediaError::UnknownStream)?;
            if input.bridge.is_some_and(|bridge| bridge != id) {
                return Err(MediaError::InvalidRoute);
            }
        }
        for (key, input) in &mut self.inputs {
            let bridge = if members.contains(key) {
                Some(id)
            } else if input.bridge == Some(id) {
                None
            } else {
                input.bridge
            };
            if input.bridge != bridge {
                input.frames.clear();
                input.bridge = bridge;
                input.mix_rate = input.frames.rate();
            }
        }
        self.update_rate(id);
        Ok(())
    }

    pub fn gate(&mut self, key: &K, gate: Gate) -> Result<(), MediaError> {
        self.gates(key, gate, gate)
    }

    pub fn gates(
        &mut self,
        key: &K,
        gate: Gate,
        generated_audio_gate: Gate,
    ) -> Result<(), MediaError> {
        let input = self.inputs.get_mut(key).ok_or(MediaError::UnknownStream)?;
        if input.gate != gate {
            input.frames.clear();
            input.gate = gate;
        }
        input.generated_audio_gate = generated_audio_gate;
        Ok(())
    }

    pub fn push(&mut self, key: &K, frame: Frame) -> Result<(), MediaError> {
        let input = self.inputs.get_mut(key).ok_or(MediaError::UnknownStream)?;
        if frame.samples().len() * 50 != frame.rate() as usize {
            return Err(MediaError::InvalidFrame);
        }
        input.frames.push(frame.resample(input.frames.rate())?)
    }

    pub fn tick(&mut self) -> Result<Vec<(K, Frame)>, MediaError> {
        Ok(self.tick_with_recordings()?.channels.clone())
    }

    pub fn tick_with_recordings(&mut self) -> Result<&MixedAudio<K>, MediaError> {
        self.tick_with_playback(&[])
    }

    pub fn tick_with_playback(
        &mut self,
        playback: &[(AudioTarget<K>, Frame)],
    ) -> Result<&MixedAudio<K>, MediaError> {
        self.tick_with_music(playback, &[])
    }

    // The result stays valid until the next tick.
    pub fn tick_with_music(
        &mut self,
        playback: &[(AudioTarget<K>, Frame)],
        music: &[(K, Gate, Frame)],
    ) -> Result<&MixedAudio<K>, MediaError> {
        self.tick_with_sources(
            playback.iter().map(|(target, frame)| (target, frame)),
            music.iter().map(|(key, gate, frame)| (key, *gate, frame)),
        )
    }

    pub fn tick_with_sources<'a>(
        &mut self,
        playback: impl Iterator<Item = (&'a AudioTarget<K>, &'a Frame)> + Clone,
        music: impl Iterator<Item = (&'a K, Gate, &'a Frame)> + Clone,
    ) -> Result<&MixedAudio<K>, MediaError>
    where
        K: 'a,
    {
        self.tick_for_bridge_recordings(playback, music, |_| true)
    }

    pub fn tick_for_bridge_recordings<'a>(
        &mut self,
        playback: impl Iterator<Item = (&'a AudioTarget<K>, &'a Frame)> + Clone,
        music: impl Iterator<Item = (&'a K, Gate, &'a Frame)> + Clone,
        record_bridge: impl Fn(u64) -> bool,
    ) -> Result<&MixedAudio<K>, MediaError>
    where
        K: 'a,
    {
        if playback
            .clone()
            .count()
            .checked_add(music.clone().count())
            .filter(|count| *count <= 64)
            .is_none()
        {
            return Err(MediaError::Capacity);
        }
        for (target, frame) in playback.clone() {
            if frame.rate() != 48000 || frame.samples().len() != MAX_SAMPLES {
                return Err(MediaError::InvalidFrame);
            }
            match target {
                AudioTarget::Channel(key) if !self.inputs.contains_key(key) => {
                    return Err(MediaError::UnknownStream)
                }
                AudioTarget::Channel(_) | AudioTarget::Bridge(_) => {}
            }
        }
        if music.clone().enumerate().any(|(index, (key, _, _))| {
            music
                .clone()
                .skip(index + 1)
                .any(|(other, _, _)| other == key)
        }) {
            return Err(MediaError::InvalidRoute);
        }
        for (key, _, frame) in music.clone() {
            if frame.rate() != 48000 || frame.samples().len() != MAX_SAMPLES {
                return Err(MediaError::InvalidFrame);
            }
            if !self.inputs.contains_key(key) {
                return Err(MediaError::UnknownStream);
            }
        }
        let Self {
            inputs,
            heard,
            sums,
            order,
            mixed,
            ..
        } = self;
        // Each bridge adds every received voice once.
        heard.clear();
        sums.clear();
        #[cfg(test)]
        let mut passes = 0_usize;
        for input in inputs.values_mut() {
            let frame = input
                .frames
                .pop()
                .filter(|_| input.gate.receives())
                .map(|frame| frame.resample(input.mix_rate))
                .transpose()?;
            if let Some(bridge) = input.bridge {
                let sum = bridge_sum(sums, bridge, input.mix_rate);
                if let Some(frame) = &frame {
                    add(&mut sum.samples, frame);
                    #[cfg(test)]
                    {
                        passes += 1;
                    }
                }
            }
            heard.push(frame);
        }
        for (target, _) in playback.clone() {
            match target {
                AudioTarget::Bridge(bridge) => {
                    bridge_sum(sums, *bridge, 48000);
                }
                AudioTarget::Channel(_) => {}
            }
        }
        let mut samples = [0i32; MAX_SAMPLES];
        for (((key, input), heard), (_, output)) in
            inputs.iter().zip(heard.iter()).zip(&mut mixed.channels)
        {
            let sum = &mut samples[..input.mix_rate as usize / 50];
            let hold = music.clone().find(|(target, _, _)| *target == key);
            let bridge = input
                .bridge
                .filter(|_| hold.is_none() && input.gate.sends())
                .and_then(|id| sums.iter().find(|total| total.id == id));
            if let Some(total) = bridge {
                sum.copy_from_slice(&total.samples[..sum.len()]);
            } else {
                sum.fill(0);
            }
            if let Some((_, generated_gate, frame)) = hold {
                if generated_gate.sends() {
                    add(sum, &frame.resample(input.mix_rate)?);
                }
            } else {
                // A member hears its bridge without its own voice.
                if let (Some(_), Some(own)) = (bridge, heard) {
                    for (sum, sample) in sum.iter_mut().zip(own.samples()) {
                        *sum -= i32::from(*sample);
                    }
                    #[cfg(test)]
                    {
                        passes += 1;
                    }
                }
                for (target, frame) in playback.clone() {
                    let permitted = match target {
                        AudioTarget::Channel(destination) => {
                            destination == key && input.generated_audio_gate.sends()
                        }
                        AudioTarget::Bridge(destination) => {
                            Some(*destination) == input.bridge && input.gate.sends()
                        }
                    };
                    if permitted {
                        add(sum, &frame.resample(input.mix_rate)?);
                    }
                }
            }
            write_clamped(output, sum, input.mix_rate);
        }
        order.clear();
        order.extend((0..sums.len()).filter(|&index| record_bridge(sums[index].id)));
        order.sort_unstable_by_key(|index| sums[*index].id);
        mixed.bridges.clear();
        for index in order.iter() {
            let bridge = &mut sums[*index];
            for (target, frame) in playback.clone() {
                if *target == AudioTarget::Bridge(bridge.id) {
                    add(&mut bridge.samples, &frame.resample(bridge.rate)?);
                }
            }
            let mut frame = Frame::new(&[0], bridge.rate)?;
            write_clamped(
                &mut frame,
                &bridge.samples[..bridge.rate as usize / 50],
                bridge.rate,
            );
            mixed.bridges.push((bridge.id, frame));
        }
        #[cfg(test)]
        {
            self.passes = passes;
        }
        Ok(&self.mixed)
    }
}

fn add(sum: &mut [i32], frame: &Frame) {
    for (sum, sample) in sum.iter_mut().zip(frame.samples()) {
        *sum += i32::from(*sample);
    }
}

fn write_clamped(frame: &mut Frame, sum: &[i32], rate: u32) {
    if frame.len > sum.len() {
        frame.samples[sum.len()..frame.len].fill(0);
    }
    frame.len = sum.len();
    frame.rate = rate;
    for (target, source) in frame.samples[..frame.len].iter_mut().zip(sum) {
        *target = (*source).clamp(i16::MIN.into(), i16::MAX.into()) as i16;
    }
}

// The running sum of one bridge, which starts at silence.
fn bridge_sum(sums: &mut Vec<BridgeSum>, id: u64, rate: u32) -> &mut BridgeSum {
    if let Some(index) = sums.iter().position(|sum| sum.id == id) {
        return &mut sums[index];
    }
    let index = sums.len();
    sums.push(BridgeSum {
        id,
        rate,
        samples: [0; MAX_SAMPLES],
    });
    &mut sums[index]
}

#[cfg(test)]
mod tests {
    use super::{Frame, MediaError, Mixer};

    #[test]
    fn joining_or_leaving_keeps_the_other_channel_outputs() -> Result<(), MediaError> {
        use std::cell::Cell;

        #[derive(PartialEq, Eq, PartialOrd, Ord)]
        struct Key<'a>(u8, &'a Cell<usize>);

        impl Clone for Key<'_> {
            fn clone(&self) -> Self {
                self.1.set(self.1.get() + 1);
                Self(self.0, self.1)
            }
        }

        let clones = Cell::new(0);
        let mut mixer = Mixer::new(4);
        for id in [1, 3, 4] {
            mixer.insert_at_rate(Key(id, &clones), 8000)?;
        }
        mixer.tick_with_recordings()?;
        clones.set(0);
        mixer.insert_at_rate(Key(2, &clones), 8000)?;
        let channels = &mixer.tick_with_recordings()?.channels;
        assert!(channels.iter().map(|(key, _)| key.0).eq([1, 2, 3, 4]));
        assert_eq!(clones.get(), 1);
        clones.set(0);
        assert!(mixer.remove(&Key(3, &clones)));
        let channels = &mixer.tick_with_recordings()?.channels;
        assert!(channels.iter().map(|(key, _)| key.0).eq([1, 2, 4]));
        assert_eq!(clones.get(), 0);
        Ok(())
    }

    #[test]
    fn a_steady_set_of_members_reuses_the_stored_result() -> Result<(), MediaError> {
        let mut mixer = Mixer::new(8);
        let keys: Vec<u32> = (0..4).collect();
        for key in &keys {
            mixer.insert(*key)?;
        }
        mixer.bridge(1, &keys)?;
        let mut stored = Vec::with_capacity(3);
        for _ in 0..3 {
            for key in &keys {
                mixer.push(key, Frame::new(&[100; 960], 48000)?)?;
            }
            let mixed = mixer.tick_with_music(&[], &[])?;
            stored.push((mixed.channels.as_ptr(), mixed.bridges.as_ptr()));
            assert_eq!(mixed.channels.len(), 4);
        }
        assert_eq!(stored[1], stored[2]);
        let capacities = (
            mixer.heard.capacity(),
            mixer.sums.capacity(),
            mixer.order.capacity(),
        );
        mixer.tick_with_music(&[], &[])?;
        assert_eq!(
            capacities,
            (
                mixer.heard.capacity(),
                mixer.sums.capacity(),
                mixer.order.capacity()
            )
        );
        mixer.insert(9)?;
        assert_eq!(mixer.tick_with_music(&[], &[])?.channels.len(), 5);
        Ok(())
    }

    #[test]
    fn the_frame_passes_of_a_bridge_tick_grow_with_its_member_count() -> Result<(), MediaError> {
        for members in [2_u32, 8, 64] {
            let mut mixer = Mixer::new(64);
            let keys: Vec<u32> = (0..members).collect();
            for key in &keys {
                mixer.insert(*key)?;
            }
            mixer.bridge(1, &keys)?;
            for key in &keys {
                mixer.push(key, Frame::new(&[100; 960], 48000)?)?;
            }
            mixer.passes = 0;
            mixer.tick()?;
            assert!(
                mixer.passes <= 2 * members as usize,
                "{members} members took {} frame passes",
                mixer.passes
            );
        }
        Ok(())
    }
}
