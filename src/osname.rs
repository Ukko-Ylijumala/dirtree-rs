// Copyright (c) 2026 Mikko Tanner. All rights reserved.

/*!
Lossless names: filesystem names that are not UTF-8, carried as `str`.

A Unix name is a string of bytes, but the tree interns names in a
[UniqueStrStore](stringstore::UniqueStrStore), which holds `str`. A
lossy conversion would replace each invalid byte with U+FFFD. The entry
then comes back as a path naming another file, or none, and two names
that differ only in such bytes become one entry, hiding the other.
A scanner that treats its files as hostile cannot have that.

So names are encoded instead, by [miniutils::osname], where the scheme
is written out: valid UTF-8 stays as it is and every other byte becomes
a private-use character, one to one. [decode_name] undoes it; every
path the tree builds for the kernel goes through it
([Directory::path](super::Directory::path) and the like).

Every name in the tree's string store, and every `&str` path its API
takes or returns, is in this encoded form. For a UTF-8 name it is the
name itself.
*/

pub use miniutils::osname::{decode_name, decode_os, decode_path, encode_name, encode_os, is_escaped};
