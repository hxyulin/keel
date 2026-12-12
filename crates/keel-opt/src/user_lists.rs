//! Ordered users for SSA values. Each pass stores all its edges in one
//! buffer, including values with just one use.

use crate::scratch::{Pooled, Scratch};
use keel_ir::{EntityRef, Value};

const NIL: u32 = u32::MAX;

pub(crate) struct UserLists<T>
where
    (u32, T): Pooled,
{
    /// First and last node for each value.
    ends: Scratch<(u32, u32)>,
    /// Next node and user in insertion order.
    nodes: Scratch<(u32, T)>,
}

impl<T: Copy> UserLists<T>
where
    (u32, T): Pooled,
{
    pub(crate) fn new(values: usize, capacity: usize) -> Self {
        let mut nodes = Scratch::new();
        nodes.reserve(capacity);
        Self {
            ends: Scratch::filled(values, (NIL, NIL)),
            nodes,
        }
    }

    pub(crate) fn push(&mut self, value: Value, user: T) {
        assert!(
            self.nodes.len() < NIL as usize,
            "too many uses in one function"
        );
        let node = self.nodes.len() as u32;
        self.nodes.push((NIL, user));
        self.link(value, node, node);
    }

    fn link(&mut self, value: Value, first: u32, last: u32) {
        let (head, tail) = &mut self.ends[value.index()];
        if *tail == NIL {
            *head = first;
        } else {
            self.nodes[*tail as usize].0 = first;
        }
        *tail = last;
    }

    pub(crate) fn last(&self, value: Value) -> Option<T> {
        let tail = self.ends[value.index()].1;
        (tail != NIL).then(|| self.nodes[tail as usize].1)
    }

    pub(crate) fn get(&self, value: Value) -> impl Iterator<Item = T> {
        let mut node = self.ends[value.index()].0;
        std::iter::from_fn(move || {
            if node == NIL {
                return None;
            }
            let (next, user) = self.nodes[node as usize];
            node = next;
            Some(user)
        })
    }

    pub(crate) fn resize(&mut self, values: usize) {
        self.ends.resize(values, (NIL, NIL));
    }

    /// Unlink all occurrences of a user and return the number removed.
    pub(crate) fn remove(&mut self, value: Value, user: T) -> u32
    where
        T: PartialEq,
    {
        let (first, last) = &mut self.ends[value.index()];
        let (mut prev, mut node) = (NIL, *first);
        let mut removed = 0;
        while node != NIL {
            let (next, current) = self.nodes[node as usize];
            if current == user {
                if prev == NIL {
                    *first = next;
                } else {
                    self.nodes[prev as usize].0 = next;
                }
                if next == NIL {
                    *last = prev;
                }
                removed += 1;
            } else {
                prev = node;
            }
            node = next;
        }
        removed
    }

    /// Redirect all users of a replaced value without copying the list.
    pub(crate) fn move_list(&mut self, from: Value, to: Value) {
        let (first, last) = std::mem::replace(&mut self.ends[from.index()], (NIL, NIL));
        if first != NIL {
            self.link(to, first, last);
        }
    }
}
