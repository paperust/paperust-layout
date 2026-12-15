# paperust-layout

Text layout for an e-reader: line breaking, hyphenation, justification and pagination in bounded
memory. Part of the [Paperust] firmware; pages match the C++ reader of the [PapyriX] firmware word
for word.

## Features

- `ParsedText` and `Page`: line breaking with hyphenation, justification, pictures on pages, pages
  stored in batches.
- The `ContentParser` trait the book formats implement, and plain text with encoding detection
  (UTF-8, Windows-1251, KOI8-R, CP1252).
- Arabic and Thai text through paperust-text.

The crate builds on `std` and has no `unsafe` code (`unsafe_code = "forbid"`).

## Dependencies

Other Paperust repositories, as git dependencies (a tag or rev is pinned when they are published):
[paperust-text](https://github.com/paperust/paperust-text),
[paperust-fonts](https://github.com/paperust/paperust-fonts),
[paperust-hyphen](https://github.com/paperust/paperust-hyphen).

`tests/pages.rs` lays out the reference books of paperust-formats and compares them with its page
goldens (`testdata/books`, `testdata/golden/pages`), read through `PAPERUST_FORMATS_DIR`, which the
shared Cargo configuration sets to the paperust-formats checkout.

## Development

To build against local checkouts, place the Paperust repositories side by side and put the shared
Cargo configuration in their parent directory. Cargo loads every patch, so every library repository
must be checked out:

```text
<root>/.cargo/config.toml   [patch."https://github.com/paperust/<repo>"] -> <root>/<repo>, [env] test-data dirs
<root>/paperust-layout/     this repository
<root>/paperust-*/          the other library repositories
```

The firmware repository ([paperust](https://github.com/paperust/paperust)) keeps that file in
`tools/siblings/config.toml` and installs it with `just siblings`; CI copies it from a checkout of
that repository. Until the repositories are published, `Cargo.lock` must hold the patched packages;
without it Cargo first tries to fetch the GitHub URLs.

```sh
nix develop -c just check   # fmt, clippy -D warnings, tests
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option. It contains code derived from the PapyriX firmware (MIT, Copyright (c) 2026 Pavel
Liashkov); see [NOTICE](NOTICE).

[PapyriX]: https://github.com/bigbag/papyrix-reader
[Paperust]: https://github.com/paperust/paperust
