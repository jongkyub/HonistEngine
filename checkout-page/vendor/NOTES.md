# Vendored @base-org/account

- Package: `@base-org/account`, version 2.6.0
- Tarball: https://registry.npmjs.org/@base-org/account/-/account-2.6.0.tgz
- Tarball SHA-512 (base64, equal to `dist.integrity` in the registry record): `bLI815ZcE+YNEbbAMA5mb+yT6gQjl4AvfrH8h3numQjdcbPkRmrqCRKJHhVinBdMwxGHAwbEm5QuMDW8bP3LCg==`
- File: `package/dist/base-account.min.js`, 823,297 bytes, SHA-256 `efca68f8f99e74fbef4fd54e700e67bdb8564480da804c21608e672cb70754ea`

`base-account.min.js` sits here unchanged from the tarball. `LICENSE` next to it is the package's own LICENSE (Apache-2.0, "Copyright (c) 2018-2025 Coinbase, Inc.").

## Bundled packages

The list of bundled files comes from `sources` and `sourcesContent` in `package/dist/base-account.min.js.map` of the same tarball; that map is not vendored here. 88 of its 1,022 sources are the package's own `../src/` files, which `LICENSE` covers. The other 934 come from the 12 package folders below. Each licence and copyright line comes from the licence file in that version's own tarball.

| Package | Version | Place in the bundle | Licence (file) | Copyright line |
|---|---|---|---|---|
| clsx | 1.2.1 | top-level | MIT (`license`) | `Copyright (c) Luke Edwards <luke.edwards05@gmail.com> (lukeed.com)` |
| eventemitter3 | 5.0.1 | top-level | MIT (`LICENSE`) | `Copyright (c) 2014 Arnout Kazemier` |
| idb-keyval | 6.2.1 | top-level | Apache-2.0 (`LICENCE`) | `Copyright 2016, Jake Archibald` |
| ox | 0.6.9 | top-level | MIT (`LICENSE`) | `Copyright (c) 2023-present wevm` |
| preact | 10.24.2 | top-level | MIT (`LICENSE`) | `Copyright (c) 2015-present Jason Miller` |
| zustand | 5.0.3 | top-level | MIT (`LICENSE`) | `Copyright (c) 2019 Paul Henschel` |
| viem | 2.31.7 | top-level | MIT (`LICENSE`) | `Copyright (c) 2023-present weth, LLC` |
| abitype | 1.0.8 | top-level | MIT (`LICENSE`) | `Copyright (c) 2022-present weth, LLC` |
| @noble/hashes | 1.8.0 | top-level | MIT (`LICENSE`) | `Copyright (c) 2022 Paul Miller (https://paulmillr.com)` |
| @noble/curves | 1.9.2 | nested under viem | MIT (`LICENSE`) | `Copyright (c) 2022 Paul Miller (https://paulmillr.com)` |
| @noble/curves | 1.8.1 | nested under ox | MIT (`LICENSE`) | `Copyright (c) 2022 Paul Miller (https://paulmillr.com)` |
| @noble/hashes | 1.7.1 | nested under ox | MIT (`LICENSE`) | `Copyright (c) 2022 Paul Miller (https://paulmillr.com)` |

## How each version is established

Every comparison is byte for byte between the bundled `sourcesContent` and the same file in the registry tarball, with nothing stripped.

- clsx, eventemitter3, idb-keyval, ox, preact, zustand: `@base-org/account` 2.6.0 pins each one exactly in its `package.json`, and every bundled file matches that version's tarball (clsx 1 file, eventemitter3 1, idb-keyval 1, ox 24, preact 3, zustand 2).
- viem: `@base-org/account` 2.6.0 asks for `^2.31.7`; every one of the 857 bundled viem files matches viem 2.31.7's tarball, including `_esm/errors/version.js`, which holds `2.31.7`.
- abitype: viem 2.31.7 pins abitype 1.0.8, and all 16 bundled files match its tarball.
- @noble/hashes (top-level): viem 2.31.7 and @noble/curves 1.9.2 both pin 1.8.0, and all 8 bundled files match it. The same 8 files also match 1.8.1 and 1.8.2, which the registry lists as published on 2026-12-07, after `@base-org/account` 2.6.0 (2026-10-29). Versions 1.5.0 to 1.7.2 differ in 7 of the 8 files.
- @noble/curves under viem: viem 2.31.7 pins 1.9.2; all 6 bundled files match it, and no other release from 1.6.0 to 1.9.7 matches.
- @noble/curves under ox: ox 0.6.9 asks for `^1.6.0`; of every release from 1.6.0 to 1.9.7, only 1.8.1 matches all 7 bundled files.
- @noble/hashes under ox: ox 0.6.9 asks for `^1.5.0`; of every release from 1.5.0 to 1.8.2, only 1.7.1 matches all 8 bundled files, and @noble/curves 1.8.1 pins @noble/hashes 1.7.1.

## The two style hashes

The pages' content policy admits the two styles the file writes into a page through two `'sha256-…'` sources in `style-src` (`BASE_ACCOUNT_STYLES` in `crates/honist-api/src/checkout_page/mod.rs`). Each source is the base64 of the SHA-256 of the style's text, as UTF-8 bytes. Each text is one JavaScript string literal in the file, read the way JavaScript reads it: the escapes `\n`, `\t`, `\\`, `\'`, and `\"` become the characters they stand for, and nothing else changes.

- The dialog's style: the literal right after `ah("style",{children:`, 5,813 characters, `sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=`.
- The dialog's font: the literal right after `e.textContent=`, the one that starts with `'\n@font-face`, 52,287 characters, `sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk=`.

The minifier names `ah` and `e` belong to this version; another version can name them otherwise.

The file writes both styles only when it shows its dialog, after the browser blocked its window. A wrong hash, for either style, makes these tests fail:

- `checkout_page::pages::base_account::a_blocked_base_account_window_opens_from_the_sdks_dialog` and `checkout_page::pages::base_account::a_blocked_base_account_window_on_the_link_page_opens_from_the_sdks_dialog`, at "policy violations with the SDK's dialog on screen": the browser refuses the style (`style-src-elem`), and the test reads that refusal. These two tests check the hashes against the file.
- `checkout_page::routes::the_page_and_its_files_carry_the_security_headers` and `link_pages::the_link_page_loads_its_script_and_style_from_the_engine`, which compare the whole policy with their own copy of it. They fail when the constant changes, whether or not the new hash fits the file.

A payment through Base Account whose window opens at the first try passes with either hash wrong.
