/// A fixed-size ring initialized with one full buffer of startup silence.
pub(super) struct DelayLine<T, const LEN: usize> {
    data: [T; LEN],
    next: usize,
}

impl<T: Copy + Default, const LEN: usize> DelayLine<T, LEN> {
    pub(super) fn new() -> Self {
        Self::filled(T::default())
    }
}

impl<T: Copy, const LEN: usize> DelayLine<T, LEN> {
    pub(super) fn filled(value: T) -> Self {
        Self {
            data: [value; LEN],
            next: 0,
        }
    }

    pub(super) fn push(&mut self, sample: T) -> T {
        let delayed = std::mem::replace(&mut self.data[self.next], sample);
        self.next = (self.next + 1) % LEN;
        delayed
    }

    pub(super) fn copy_history(&self, output: &mut [T; LEN]) {
        let (tail, head) = output.split_at_mut(LEN - self.next);
        tail.copy_from_slice(&self.data[self.next..]);
        head.copy_from_slice(&self.data[..self.next]);
    }
}
