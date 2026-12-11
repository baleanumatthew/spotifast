# SoundTouch sources and rebuilding

Spotifast's own source remains MIT licensed. Its pitch and tempo processing
links SoundTouch and the `soundtouch` Rust bindings under LGPL 2.1. The complete
license is in `LICENSE-SOUNDTOUCH`.

Each release provides the corresponding Spotifast source archive and a
`spotifast-vVERSION-soundtouch-source.tar.gz` archive on the same GitHub release
page. The latter contains the exact, checksum-verified `soundtouch` and
`soundtouch-ffi` crate archives from `Cargo.lock`. `soundtouch-ffi` includes the
native SoundTouch C++ source. No changes to either library are made by Spotifast.

To rebuild with your own version of these libraries:

1. Extract the Spotifast source archive and both `.crate` archives (they are
   gzip-compressed tar archives). Keep the crates in separate directories.
2. Follow `docs/_guide/getting-started.md` for the Rust, C++ and platform build
   tools. You can build without MilkDrop using `--no-default-features`.
3. Make your changes to either SoundTouch source directory.
4. From the Spotifast source directory, build with local Cargo patches:

   ```sh
   cargo build --release \
     --config 'patch.crates-io.soundtouch.path="/path/to/soundtouch-0.5.4"' \
     --config 'patch.crates-io.soundtouch-ffi.path="/path/to/soundtouch-ffi-0.4.1"'
   ```

   Cargo updates the local lockfile to use your source directories. The result
   is in `target/release/spotifast` (`spotifast.exe` on Windows). You can replace
   your installed executable with this build. The LGPL libraries can be modified
   and the application rebuilt and relinked for your own use; reverse engineering
   for debugging those modifications is permitted by their license.
