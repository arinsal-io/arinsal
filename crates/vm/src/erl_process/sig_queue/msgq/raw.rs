//! Port of erts/emulator/beam/erl_message.h (ErtsMessage and erts_msg_attached_data_size).

use super::raw;
use super::{MessageQueueList, MessageWords, OwnedSignal, RecvMarker, Sig, SignalHost};

impl<T: SignalHost> MessageQueueList<'_, T> {
    /// Iterate over the messages and their inline fragment words, passing receive markers.
    pub fn iter_with_fragments(&self) -> impl Iterator<Item = (&MessageWords, Option<&[u64]>)> {
        let mut node = self.q().first;
        std::iter::from_fn(move || {
            loop {
                let current = node?;
                node = Sig::load_next(Sig::next_field(current));
                if RecvMarker::of(current).is_some() {
                    continue;
                }
                let current = raw::typed(current);
                // SAFETY: the queue borrow keeps the message and its inline fragment live.
                let fragment = unsafe { OwnedSignal::<T>::fragment_words_of(current) };
                return Some((OwnedSignal::<T>::message_words_of(current), fragment));
            }
        })
    }
}
