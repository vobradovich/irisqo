# Vendored UI assets

Compiled into the binary by `src/features/ui/assets.rs` and served under `/ui/assets/`.
The version is part of the file name, so the files are cached as immutable.

| File | Package | License | SHA-256 |
|---|---|---|---|
| `htmx-4.0.2.min.js` | [`htmx.org@4.0.2`](https://www.npmjs.com/package/htmx.org/v/4.0.2), `dist/htmx.min.js` | 0BSD | `fd25ba3fe5e44768756f23862a6daa4f928192199a121e825e882e719bc8aabd` |

To update: take the file from the npm package, rename it with the new version, update the
names in `assets.rs` and `templates/ui/layout.html`, and this table.

Check a new file against the `integrity` of its npm tarball (`npm view htmx.org@X dist.integrity`),
not against a hash printed in a README.
