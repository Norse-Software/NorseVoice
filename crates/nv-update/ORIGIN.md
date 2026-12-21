# Origin of this crate

`src/version.rs`, `keys.rs`, `sums.rs`, `net.rs`, `release.rs`, `error.rs` and `job.rs` are adapted
copies of the updater of Norse VecPixel (`crates/nvp-update`), by the same author, Norse Software.
Copied on 21 December 2026 (reuse is a copy, never a path dependency; D35 in the Norse family).
The original replaces an AppImage. Here `package.rs`, `detect.rs`, `download.rs`, `pkexec.rs`,
`helper.rs`, `prefs.rs` and the program `norse-voice-update-helper` are new: they install a
distribution package.

`release-keys.txt` holds the same public release key.

The original is under the MIT licence:

> MIT License
>
> Copyright (c) 2026 Norse Software
>
> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all
> copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
> SOFTWARE.

Norse Voice as a whole is GPL-3.0-or-later, and so are the changes made here.
