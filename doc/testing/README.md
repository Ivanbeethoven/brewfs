# Testing Documents

This directory contains repeatable test guidance and regression context. Keep
new test harness documentation here; dated implementation plans should stay
under `../superpowers/plans/`.

- [Windows 文件系统回归与压力测试](windows.md) covers peer mounts, WinFsp external tests and DiskSpd.
- [docker-compose-test-guide.md](docker-compose-test-guide.md): Docker compose
  test entry points and CI-oriented workflows.
- [test-script-reference.md](test-script-reference.md): complete script-level
  reference for Rust, Compose, performance, KVM, distributed, and legacy test
  entry points.
- [fs-test-suite-matrix.md](fs-test-suite-matrix.md): filesystem correctness
  suite matrix, manual extended runs, and exclude review policy.
- [bench.md](bench.md): benchmark scenarios and expectations.
- [fuzz_testing_guide.md](fuzz_testing_guide.md): fuzz testing setup.
- [file_lock_testing_guide.md](file_lock_testing_guide.md): file lock testing.
- [xfstests-091-001-fix.md](xfstests-091-001-fix.md): xfstests regression note.
