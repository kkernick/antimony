use crate::timer;
use bitcode::__private::{Decoder, View};
use bitcode::{Decode, Encode};
use rayon::{
    iter::{FromParallelIterator, IntoParallelIterator, ParallelExtend, ParallelIterator},
    slice::ParallelSliceMut,
};
use serde::{Deserialize, Serialize};
use std::mem;
use std::{borrow::Borrow, ops::Deref, slice, vec};

/// An collection of sorted, deduplication items.
///
/// `Set` requires hashing+tree searching. This has poor cache locality.
/// We almost never actually construct the `Set` ourselves, it gets made by
/// Serde/Bitcode/Clap. We also seldom modify it (Besides draining/moving).
///
/// Therefore, for most of our purpose of having a sorted, deduplicated
/// collection, simply allocating a flat vector, then sorting/deduping on init, would
/// be much faster.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Encode)]
pub struct SortVec<T: Ord>(Vec<T>);
impl<T: Ord> SortVec<T> {
    #[must_use]
    #[inline]
    pub fn new() -> Self {
        Self(Vec::default())
    }

    #[must_use]
    #[inline]
    pub fn from(mut v: Vec<T>) -> Self {
        timer!("::SortVec::from", {
            v.sort_unstable();
            v.dedup();
            Self(v)
        })
    }

    #[inline]
    pub fn remove<Q>(&mut self, x: &Q) -> bool
    where
        T: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        timer!(
            "::SortVec::remove",
            match self.0.binary_search_by(|probe| probe.borrow().cmp(x)) {
                Ok(i) => {
                    self.0.remove(i);
                    true
                }
                Err(_) => false,
            }
        )
    }

    #[inline]
    pub fn contains<Q>(&self, x: &Q) -> bool
    where
        T: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        timer!(
            "::SortVec::contains",
            self.0
                .binary_search_by(|probe| probe.borrow().cmp(x))
                .is_ok()
        )
    }

    #[inline]
    pub fn insert(&mut self, x: T) -> bool {
        timer!("::SortVec::insert", {
            let i = self.0.partition_point(|e| *e < x);
            if self.0.get(i) == Some(&x) {
                return false;
            }
            self.0.insert(i, x);
            true
        })
    }

    #[inline]
    pub fn iter(&self) -> slice::Iter<'_, T> {
        self.0.iter()
    }

    #[inline]
    #[must_use]
    pub const fn as_slice(&self) -> &[T] {
        self.0.as_slice()
    }

    #[rustfmt::skip]
    #[allow(clippy::arithmetic_side_effects)]
    /// Merge two `SortVec`'s together.
    fn merger(a: Vec<T>, b: Vec<T>) -> Vec<T> {
        let mut out = Vec::with_capacity(a.len() + b.len());
        let mut a = a.into_iter();
        let mut b = b.into_iter();
        let mut ac = a.next();
        let mut bc = b.next();
        loop {
            match (ac.take(), bc.take()) {
                (Some(x), Some(y)) if x < y => {
                    out.push(x); ac = a.next(); bc = Some(y);
                }
                (Some(x), Some(y)) if y < x => {
                    out.push(y); bc = b.next(); ac = Some(x);
                }
                (Some(x), Some(_)) => {
                    out.push(x); ac = a.next(); bc = b.next();
                }
                (Some(x), None) => { out.push(x); out.extend(a); break; }
                (None, Some(y)) => { out.push(y); out.extend(b); break; }
                (None, None) => break,
            }
        }

        out
    }

    #[allow(
        clippy::unwrap_used,
        clippy::missing_panics_doc,
        reason = "We guard against empty"
    )]
    pub fn merge(&mut self, other: Self) {
        timer!("::SortVec_merge", {
            if other.0.is_empty() {
                return;
            }
            if self.0.is_empty() {
                self.0 = other.0;
                return;
            }

            // Disjoint ranges: nothing to interleave, no cross-duplicates possible.
            if self.0.last().unwrap() < other.0.first().unwrap() {
                self.0.extend(other.0);
                return;
            }
            if other.0.last().unwrap() < self.0.first().unwrap() {
                let mut merged = other.0;
                merged.extend(mem::take(&mut self.0));
                self.0 = merged;
                return;
            }

            let a = mem::take(&mut self.0);
            self.0 = Self::merger(a, other.0);
        });
    }
}
impl<T: Ord> Deref for SortVec<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.0
    }
}
impl<T: Ord> FromIterator<T> for SortVec<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut v: Vec<T> = iter.into_iter().collect();
        v.sort_unstable();
        v.dedup();
        Self(v)
    }
}
impl<T: Ord> IntoIterator for SortVec<T> {
    type Item = T;
    type IntoIter = vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
impl<'a, T: Ord> IntoIterator for &'a SortVec<T> {
    type Item = &'a T;
    type IntoIter = slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}
impl<T: Ord> From<Vec<T>> for SortVec<T> {
    fn from(value: Vec<T>) -> Self {
        Self::from(value)
    }
}
#[allow(clippy::absolute_paths)]
impl<T: Ord + Send> IntoParallelIterator for SortVec<T> {
    type Item = T;
    type Iter = rayon::vec::IntoIter<T>;
    fn into_par_iter(self) -> Self::Iter {
        self.0.into_par_iter()
    }
}
#[allow(clippy::absolute_paths)]
impl<'a, T: Ord + Sync> IntoParallelIterator for &'a SortVec<T> {
    type Item = &'a T;
    type Iter = rayon::slice::Iter<'a, T>;
    fn into_par_iter(self) -> Self::Iter {
        self.0.into_par_iter()
    }
}
impl<T: Ord + Send> ParallelExtend<T> for SortVec<T> {
    fn par_extend<I>(&mut self, par_iter: I)
    where
        I: IntoParallelIterator<Item = T>,
    {
        let mut v: Vec<T> = par_iter.into_par_iter().collect();
        v.par_sort_unstable();
        v.dedup();
        self.merge(Self(v));
    }
}
impl<T: Ord + Send> FromParallelIterator<T> for SortVec<T> {
    fn from_par_iter<I: IntoParallelIterator<Item = T>>(par_iter: I) -> Self {
        let mut v: Vec<T> = par_iter.into_par_iter().collect();
        v.par_sort_unstable();
        v.dedup();
        Self(v)
    }
}
impl<'de, T: Ord + Deserialize<'de>> Deserialize<'de> for SortVec<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut v = <Vec<T> as Deserialize>::deserialize(deserializer)?;
        v.sort_unstable();
        v.dedup();
        Ok(Self(v))
    }
}
impl<'a, T: Ord + Decode<'a>> Decode<'a> for SortVec<T> {
    type Decoder = SortVecDecoder<'a, T>;
}

/// Implementation for bitcode encoding+decoding
#[allow(clippy::missing_docs_in_private_items)]
pub struct SortVecDecoder<'a, T: Decode<'a>> {
    inner: <Vec<T> as Decode<'a>>::Decoder,
}
impl<'a, T: Decode<'a>> Default for SortVecDecoder<'a, T> {
    #[allow(clippy::default_trait_access)]
    fn default() -> Self {
        Self {
            inner: Default::default(),
        }
    }
}
impl<'a, T: Decode<'a>> View<'a> for SortVecDecoder<'a, T> {
    fn populate(&mut self, input: &mut &'a [u8], length: usize) -> Result<(), bitcode::Error> {
        self.inner.populate(input, length)
    }
}
impl<'a, T: Ord + Decode<'a>> Decoder<'a, SortVec<T>> for SortVecDecoder<'a, T> {
    fn decode(&mut self) -> SortVec<T> {
        // `inner` is `Decoder<'a, Vec<T>>`, so this decodes the whole sequence.
        SortVec::from(self.inner.decode())
    }
}
