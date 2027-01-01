The release stages the native library of this platform at native/windows-x86_64/ish_core.dll before it tags this module; the generated tree
carries this file only, so the SDK builds (and finds no bundled copy) without the staged library.
