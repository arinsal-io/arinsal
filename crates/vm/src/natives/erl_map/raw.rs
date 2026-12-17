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
    leaf_pending: bool,
    leaf_builder: Option<HashmapFromPairs>,
    hashmap_builder: Option<HashmapBuild>,
}

impl MapBuildWalk {
    /// Run the initial YCF entry with local validation state. Only a yield saves a walk.
    // Port of erts/emulator/beam/erl_map.c:278-365 (maps_from_keys_2_helper,
    // maps_from_list_1_helper), OTP-29.1.1.
    pub(super) fn start(
        list: Term,
        fill: Term,
        heap: &mut ProcessHeapHandle<'_>,
        reds: &mut i64,
        random: &mut impl FnMut() -> u32,
        trap_state: &mut Option<Self>,
    ) -> Result<Term, MapError> {
        let mut cursor = list;
        let mut size = 0;
        let mut remaining = *reds;
        if !Self::validate_list(fill, &mut cursor, &mut size, &mut remaining)? {
            *trap_state = Some(Self {
                list,
                fill,
                cursor,
                size,
                leaf_pending: false,
                leaf_builder: None,
                hashmap_builder: None,
            });
            *reds = remaining;
            return Ok(Term::NON_VALUE);
        }
        if size <= arinsal_maps::LIMIT {
            let result = Self::flatmap_from_validated_list(heap, list, fill, size);
            *reds = remaining;
            return Ok(result);
        }

        let mut walk = Self {
            list,
            fill,
            cursor: list,
            size,
            leaf_pending: false,
            leaf_builder: Some(HashmapFromPairs::new(size, heap)),
            hashmap_builder: None,
        };
        let result = walk.step(heap, &mut remaining, random)?;
        *reds = remaining;
        if let Some(result) = result {
            return Ok(result);
        }
        *trap_state = Some(walk);
        Ok(Term::NON_VALUE)
    }

    fn badarg() -> MapError {
        MapError::Badarg(Term::NIL)
    }

    fn validate_item(fill: Term, item: Term) -> Result<(), MapError> {
        if fill.is_non_value() {
            Tuple2::try_from(item).map_err(|_| Self::badarg())?;
        }
        Ok(())
    }

    // Port of the validation loops in erl_map.c:278-365, OTP-29.1.1.
    fn validate_list(
        fill: Term,
        cursor: &mut Term,
        size: &mut usize,
        reds: &mut i64,
    ) -> Result<bool, MapError> {
        while let Some(cons) = Cons::list_val(*cursor) {
            *reds -= 1;
            if *reds <= 0 {
                // YCF_CONSUME_REDS saves the current item before validating it.
                return Ok(false);
            }
            Self::validate_item(fill, cons.head())?;
            *size += 1;
            *cursor = cons.tail();
        }
        if *cursor != Term::NIL {
            return Err(Self::badarg());
        }
        Ok(true)
    }

    // Port of the call to flatmap_from_validated_list in erl_map.c:304,356, OTP-29.1.1.
    fn flatmap_from_validated_list(
        heap: &mut ProcessHeapHandle<'_>,
        mut cursor: Term,
        fill: Term,
        size: usize,
    ) -> Term {
        let pairs = std::iter::from_fn(move || {
            let cons = Cons::list_val(cursor)?;
            let item = cons.head();
            cursor = cons.tail();
            Some(Self::pair(fill, item))
        });
        arinsal_maps::from_small_pairs(size, pairs, heap)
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
            return Ok(self.step_hashmap(heap, reds, random));
        }

        if self.leaf_builder.is_none() {
            let cons = Cons::list_val(self.cursor).expect("validation yielded on a cons");
            Self::validate_item(self.fill, cons.head())?;
            let mut cursor = cons.tail();
            let mut size = self.size + 1;
            if !Self::validate_list(self.fill, &mut cursor, &mut size, &mut remaining_reds)? {
                self.cursor = cursor;
                self.size = size;
                *reds = remaining_reds;
                return Ok(None);
            }
            if size <= arinsal_maps::LIMIT {
                let result = Self::flatmap_from_validated_list(heap, self.list, self.fill, size);
                *reds = remaining_reds;
                return Ok(Some(result));
            }

            self.cursor = self.list;
            self.leaf_builder = Some(HashmapFromPairs::new(size, heap));
        }

        let mut cursor = self.cursor;
        let fill = self.fill;
        let builder = self.leaf_builder.as_mut().expect("hashmap leaf builder");
        if self.leaf_pending {
            let cons = Cons::list_val(cursor).expect("yielded on a cons");
            let (key, value) = Self::pair(fill, cons.head());
            builder.push(key, value);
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
            builder.push(key, value);
            cursor = cons.tail();
        }

        let builder = self.leaf_builder.take().expect("hashmap leaf builder");
        self.hashmap_builder = Some(builder.finish_leaves(heap.0));
        let result = self.step_hashmap(heap, &mut remaining_reds, random);
        *reds = remaining_reds;
        Ok(result)
    }

    // Port of erl_map.c:534-591 (factory completion, array free, flatmap conversion).
    fn step_hashmap(
        &mut self,
        heap: &mut ProcessHeapHandle<'_>,
        reds: &mut i64,
        random: &mut impl FnMut() -> u32,
    ) -> Option<Term> {
        let map = self
            .hashmap_builder
            .as_mut()
            .expect("hashmap builder")
            .step(reds, heap.0, random)?;
        self.hashmap_builder = None;
        Some(arinsal_maps::flatmap_if_small(map, heap))
    }
}
