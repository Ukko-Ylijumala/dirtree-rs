// Copyright (c) 2024-2026 Mikko Tanner. All rights reserved.

use custom_xxh3::QuickXxh3Builder;

/**
[BuildHasher](std::hash::BuildHasher) for the trie's
[`HashMap`](std::collections::HashMap)s: custom_xxh3's [QuickXxh3Builder].
The keys are interned `u32` name indices, so a hash is one short input: a
`QuickXxh3Hasher` hashes it from registers (~1 ns), where a streaming
`Xxh3` costs ~15 ns to set up per map operation. The hashes are the same
as before (custom_xxh3's default secret, seed 0).
*/
pub type DirTreeXxh3Hasher = QuickXxh3Builder;
