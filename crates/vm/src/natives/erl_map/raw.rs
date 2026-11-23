//! Raw continuation state for the map constructor's YCF loops.
//!
//! Port of erts/emulator/beam/erl_map.c (maps_from_list_1_helper,
//! hashmap_from_validated_list), OTP-29.1.1.

use arinsal_maps::{HashmapFromPairs, MapError};
use arinsal_term::raw::{Cons, Tuple2};
use arinsal_term::{ProcessHeapHandle, Term};

/// Continuation locals for the two validated-list passes and the yielding HAMT builder.
pub(super) struct MapBuildWalk {
    list: Term,
    fill: Option<Term>,
    cursor: Term,
    size: usize,
    validation_pending: Option<Term>,
    leaf_pending: Option<Term>,
    leaf_builder: Option<HashmapFromPairs>,
    hashmap_builder: Option<HashmapFromPairs>,
}

impl MapBuildWalk {
    /// Start `maps:from_list/1`'s size and shape pass.
    pub(super) fn from_list(list: Term) -> Self {
        Self::new(list, None)
    }

    /// Start `maps:from_keys/2`'s proper-list size pass.
    pub(super) fn from_keys(list: Term, value: Term) -> Self {
        Self::new(list, Some(value))
    }

    fn new(list: Term, fill: Option<Term>) -> Self {
        Self {
            list,
            fill,
            cursor: list,
            size: 0,
            validation_pending: None,
            leaf_pending: None,
            leaf_builder: None,
            hashmap_builder: None,
        }
    }

    fn badarg() -> MapError {
        MapError::Badarg(Term::NIL)
    }

    fn validate_item(&self, item: Term) -> Result<(), MapError> {
        if self.fill.is_none() {
            Tuple2::try_from(item).map_err(|_| Self::badarg())?;
        }
        Ok(())
    }

    fn pair(&self, item: Term) -> (Term, Term) {
        if let Some(value) = self.fill {
            return (item, value);
        }
        // SAFETY: the first list loop validated every head as an arity-two tuple. The source
        // heap stays live and unmoved while the YCF state is held and while this BIF builds.
        unsafe { Tuple2::from_validated(item) }.pair()
    }

    /// Run the two YCF list loops, retaining only the locals live at each yield point.
    // Port of erts/emulator/beam/erl_map.c:321-366 (maps_from_list_1_helper) and :482-591
    // (hashmap_from_validated_list), OTP-29.1.1.
    pub(super) fn step(
        &mut self,
        heap: &mut ProcessHeapHandle<'_>,
        reds: &mut i64,
        random: &mut impl FnMut() -> u32,
    ) -> Result<Option<Term>, MapError> {
        // YCF's generated epilogue publishes the local counter only on yield or normal return;
        // BIF_ERROR exits before that write.
        let mut remaining_reds = *reds;
        if let Some(builder) = self.hashmap_builder.as_mut() {
            let result = builder
                .step(&mut remaining_reds, heap, random)
                .map_err(|_| Self::badarg());
            if result.is_ok() {
                *reds = remaining_reds;
            }
            return result;
        }

        if self.leaf_builder.is_none() {
            let mut cursor = self.cursor;
            let mut size = self.size;
            if let Some(item) = self.validation_pending.take() {
                self.validate_item(item)?;
                size += 1;
            }

            // `YCF_CONSUME_REDS(1)` is at the top of the erts loop. Keep its current item
            // pending when the consumed reduction exhausts the slice.
            while let Ok(cons) = Cons::try_from(cursor) {
                remaining_reds -= 1;
                let item = cons.head();
                let tail = cons.tail();
                if remaining_reds <= 0 {
                    self.validation_pending = Some(item);
                    self.cursor = tail;
                    self.size = size;
                    *reds = remaining_reds;
                    return Ok(None);
                }
                self.validate_item(item)?;
                size += 1;
                cursor = tail;
            }

            if cursor != Term::NIL {
                return Err(Self::badarg());
            }
            self.cursor = cursor;
            self.size = size;

            if size <= 32 {
                let mut cursor = self.list;
                let fill = self.fill;
                let pairs = std::iter::from_fn(move || {
                    if cursor == Term::NIL {
                        return None;
                    }
                    let cons = Cons::try_from(cursor).expect("validated maps list");
                    let item = cons.head();
                    cursor = cons.tail();
                    Some(if let Some(value) = fill {
                        (item, value)
                    } else {
                        // SAFETY: the first loop checked every list head as an arity-two tuple.
                        unsafe { Tuple2::from_validated(item) }.pair()
                    })
                });
                let result = arinsal_maps::from_small_pairs(size, pairs, heap)
                    .map(Some)
                    .map_err(|_| Self::badarg());
                if result.is_ok() {
                    *reds = remaining_reds;
                }
                return result;
            }

            self.cursor = self.list;
            self.leaf_builder =
                Some(HashmapFromPairs::new(size, heap).map_err(|_| Self::badarg())?);
        }

        if let Some(item) = self.leaf_pending.take() {
            let (key, value) = self.pair(item);
            self.leaf_builder
                .as_mut()
                .expect("hashmap leaf builder")
                .push(key, value)
                .map_err(|_| Self::badarg())?;
        }

        let mut cursor = self.cursor;
        while let Ok(cons) = Cons::try_from(cursor) {
            remaining_reds -= 1;
            let item = cons.head();
            let tail = cons.tail();
            if remaining_reds <= 0 {
                self.leaf_pending = Some(item);
                self.cursor = tail;
                *reds = remaining_reds;
                return Ok(None);
            }
            let (key, value) = self.pair(item);
            self.leaf_builder
                .as_mut()
                .expect("hashmap leaf builder")
                .push(key, value)
                .map_err(|_| Self::badarg())?;
            cursor = tail;
        }

        let mut builder = self.leaf_builder.take().expect("hashmap leaf builder");
        builder.finish_leaves();
        self.hashmap_builder = Some(builder);
        let result = self
            .hashmap_builder
            .as_mut()
            .expect("hashmap builder")
            .step(&mut remaining_reds, heap, random)
            .map_err(|_| Self::badarg());
        if result.is_ok() {
            *reds = remaining_reds;
        }
        result
    }
}
