//! Raw continuation state for the map constructor's YCF loops.
//!
//! Port of erts/emulator/beam/erl_map.c (maps_from_list_1_helper,
//! hashmap_from_validated_list), OTP-29.1.1.

use arinsal_maps::{HashmapFromPairs, MapError};
use arinsal_term::raw::{Cons, Tuple2};
use arinsal_term::{HashmapBuild, ProcessHeapHandle, Term};

/// Continuation locals for the two validated-list passes and the yielding HAMT builder.
pub(super) struct MapBuildWalk {
    list: Term,
    fill: Term,
    cursor: Term,
    size: usize,
    validation_pending: bool,
    leaf_pending: bool,
    leaf_builder: Option<HashmapFromPairs>,
    hashmap_builder: Option<HashmapBuild>,
}

impl MapBuildWalk {
    /// Start `maps:from_list/1`'s size and shape pass.
    pub(super) fn from_list(list: Term) -> Self {
        Self::new(list, Term::NON_VALUE)
    }

    /// Start `maps:from_keys/2`'s proper-list size pass.
    pub(super) fn from_keys(list: Term, value: Term) -> Self {
        Self::new(list, value)
    }

    fn new(list: Term, fill: Term) -> Self {
        Self {
            list,
            fill,
            cursor: list,
            size: 0,
            validation_pending: false,
            leaf_pending: false,
            leaf_builder: None,
            hashmap_builder: None,
        }
    }

    fn badarg() -> MapError {
        MapError::Badarg(Term::NIL)
    }

    fn validate_item(&self, item: Term) -> Result<(), MapError> {
        if self.fill.is_non_value() {
            Tuple2::try_from(item).map_err(|_| Self::badarg())?;
        }
        Ok(())
    }

    #[inline(always)]
    fn pair(fill: Term, item: Term) -> (Term, Term) {
        if !fill.is_non_value() {
            return (item, fill);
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
        if self.hashmap_builder.is_some() {
            return self.step_hashmap(heap, reds, random);
        }

        if self.leaf_builder.is_none() {
            let mut cursor = self.cursor;
            let mut size = self.size;
            if self.validation_pending {
                let cons = Cons::list_val(cursor).expect("yielded on a cons");
                self.validate_item(cons.head())?;
                size += 1;
                cursor = cons.tail();
                self.validation_pending = false;
            }

            // `YCF_CONSUME_REDS(1)` is at the top of the erts loop. Keep its current item
            // pending when the consumed reduction exhausts the slice.
            while let Some(cons) = Cons::list_val(cursor) {
                remaining_reds -= 1;
                if remaining_reds <= 0 {
                    self.validation_pending = true;
                    self.cursor = cursor;
                    self.size = size;
                    *reds = remaining_reds;
                    return Ok(None);
                }
                self.validate_item(cons.head())?;
                size += 1;
                cursor = cons.tail();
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
                    let cons = Cons::list_val(cursor)?;
                    let item = cons.head();
                    cursor = cons.tail();
                    Some(Self::pair(fill, item))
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

        let mut cursor = self.cursor;
        let fill = self.fill;
        let builder = self.leaf_builder.as_mut().expect("hashmap leaf builder");
        if self.leaf_pending {
            let cons = Cons::list_val(cursor).expect("yielded on a cons");
            let (key, value) = Self::pair(fill, cons.head());
            builder.push(key, value).map_err(|_| Self::badarg())?;
            cursor = cons.tail();
            self.leaf_pending = false;
        }
        while let Some(cons) = Cons::list_val(cursor) {
            remaining_reds -= 1;
            if remaining_reds <= 0 {
                self.leaf_pending = true;
                self.cursor = cursor;
                *reds = remaining_reds;
                return Ok(None);
            }
            let (key, value) = Self::pair(fill, cons.head());
            builder.push(key, value).map_err(|_| Self::badarg())?;
            cursor = cons.tail();
        }

        let builder = self.leaf_builder.take().expect("hashmap leaf builder");
        self.hashmap_builder = Some(builder.finish_leaves(heap.0));
        let result = self.step_hashmap(heap, &mut remaining_reds, random);
        if result.is_ok() {
            *reds = remaining_reds;
        }
        result
    }

    // Port of erl_map.c:534-591 (factory completion, array free, flatmap conversion).
    fn step_hashmap(
        &mut self,
        heap: &mut ProcessHeapHandle<'_>,
        reds: &mut i64,
        random: &mut impl FnMut() -> u32,
    ) -> Result<Option<Term>, MapError> {
        let mut remaining_reds = *reds;
        let result = self
            .hashmap_builder
            .as_mut()
            .expect("hashmap builder")
            .step(&mut remaining_reds, heap.0, random)
            .map_err(|_| Self::badarg());
        if result.is_ok() {
            *reds = remaining_reds;
        }
        let Some(map) = result? else {
            return Ok(None);
        };
        self.hashmap_builder = None;
        Ok(Some(arinsal_maps::flatmap_if_small(map, heap)))
    }
}
