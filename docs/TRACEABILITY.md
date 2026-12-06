# Requirement traceability (final audit)

| Requirement | Satisfied by | Proof (test) |
|---|---|---|
| No inline markers; no mid-stream splitting | Part 4 block reorder; Part 11 xz blocks / zstd frames | `parallel_blocks_give_identical_output_over_several_connections`, `multiblock_xz_decodes_in_parallel_with_identical_output` |
| In-memory metadata map, optional sidecar for resume | Parts 5, 9, 12 | `an_interrupted_run_resumes_without_refetching_everything`, `resume_after_an_abort_fetches_only_the_missing_blocks`, `a_cancelled_run_resumes_and_skips_finished_entries` |
| Probe step 1: magic bytes and Range check | Part 3 | `name_and_format_sniffers_survive_garbage` (no panic), sniff unit tests, `ranged_server_gives_identity_and_one_request`, `range_less_server_is_reported_by_the_probe` |
| Probe step 2: zip tail/directory, 7z header, RAR flags | Parts 5, 14, 15 | `twenty_files_with_four_connections_use_about_one_request_each`, `non_solid_archive_uses_about_one_request_per_folder`, `volume_flag_is_read_from_both_header_formats` |
| Mode A: entry-parallel, big entries split | Parts 7, 8 | `twenty_thousand_small_files_need_few_requests`, `one_gib_entry_extracts_correctly` |
| Mode B: bounded RAM, backpressure, hedging | Parts 4, 10 | `stalled_head_block_is_hedged`, `parallel_blocks_give_identical_output_over_several_connections` |
| Mode C: direct offset writes, no .part | Part 12 | `a_32_mib_file_over_http_with_8_connections_is_identical`, `size_not_a_multiple_of_the_block_is_byte_identical` |
| Work stealing between channels | Part 13 | `one_slow_channel_in_eight_costs_at_most_half_again` (measured 1.46x with 1 MiB blocks; about 2x with 4 MiB blocks, see BENCH) |
| 200-instead-of-206 fallback, still 1x disk | Parts 3, 10 | `a_server_without_ranges_is_read_with_exactly_one_request`, `a_server_without_ranges_is_read_with_one_request` (RAR) |
| 1x disk space, no staging | Part 9 | `one_times_disk_space_and_no_archive_or_temp_file_ever_appears` |
| Safe against hostile archives and servers | Parts 6, 15, 16 | `crates/zs-cli/tests/security.rs`, `crates/zs-net/tests/hostile.rs`, `crates/zs-cli/tests/robust.rs`, `swapping_a_directory_for_a_symlink_never_writes_outside` |

Gaps, stated plainly: the libFuzzer targets were only type-checked here; no run on Windows or
macOS; real-host runs were limited to the sandbox egress proxy (see BENCH.md); the 200 MB real-host
tar.gz gate was met on loopback only.
