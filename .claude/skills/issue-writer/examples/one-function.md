## Outcome

A size in the config is written with a unit, so `scrollback-limit = "10MB"` loads. Today `parse_size` in `size.rs` accepts only a bare number of bytes and the same line fails with `invalid size`.

## Scope

- `crates/gis-config/src/size.rs`: `parse_size` accepts the units KB, MB and GB in either case, as powers of 1,024, and its `tests` module covers criteria 1 to 4.

**Not in scope:** `config.rs` and every caller of `parse_size`, which keep calling it as they do.

## Acceptance criteria

- [ ] (1) Given the text `10MB`, when `parse_size` runs, then it returns 10,485,760.
- [ ] (2) Given the text `512kb`, when `parse_size` runs, then it returns 524,288.
- [ ] (3) Given the text `4096`, when `parse_size` runs, then it returns 4,096 as it does today.
- [ ] (4) Given the text `lots`, when `parse_size` runs, then it returns an error whose message holds `lots`.

## Definition of Done

- [ ] Branch `gho-9001-size-units`, pull request titled as this issue.
- [ ] `make check` passes.

Size XS. Blocked by: nothing.
