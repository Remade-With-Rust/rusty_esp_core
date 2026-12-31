# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.6](https://github.com/Remade-With-Rust/rusty_esp_core/compare/rusty_esp_core-v0.1.5...rusty_esp_core-v0.1.6) - 2026-12-31

### Other

- Merge origin/main into perf/ir-2026-12
- the tests compile without the std feature
- a drift past the clock saturates
- take a value's CRC from the buffer it is written through
- load the words of an entry's CRC whole
- load the words of the blank check whole
- index the pages again after a failed write
- the highest sequence number leaves with its page
- look a namespace up again after a compaction
- a page marked full with room on it is used again
- split a manifest's lines with a plain walk
- check a crate's name against a bit set
- find a tag by its length and last byte
- duplicates by a bit set, not by pairs
- read every header of a scan into one place
- erase a rewritten value from the notes of the scan that found it
- compare a key without looking for its end
- check an entry's CRC where it lies
- keep checked headers and the namespace across writes
- index the page that changed, not all of them
- choose pages from the sets, not from flash
- remember which page is active
- mark a slot without reading its word first
- copy a compacted value in runs of eight entries
- write a value's data in one run, its marks a word at a time
- read a value's data in one run, where it goes
- step over a run of erased slots at once
- count erased slots with a population count
- find the free slot a bitmap word at a time
- undo a compaction that lost its power
- a write cut short does not answer for the next one
- erase a value from its last entry to its header
- never write into slots a power loss left dirty
- a value whose page is compacted by its own rewrite is still replaced
- 2,924 active installs
- 2,865 active installs
- 2,643 active installs
- 2,507 active installs

## [0.1.5](https://github.com/Remade-With-Rust/rusty_esp_core/compare/rusty_esp_core-v0.1.4...rusty_esp_core-v0.1.5) - 2026-11-23

### Other

- 2,309 active installs
- 2,138 active installs
- 1,863 active installs
- 1,341 active installs
