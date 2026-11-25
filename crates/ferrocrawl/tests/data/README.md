`bomb.pdf`: one page whose content stream is 512 MiB of spaces, deflated twice (1.4 KB). Built with
Python's `zlib.compress(zlib.compress(b" " * 2**29, 9), 9)` in a minimal PDF with
`/Filter[/FlateDecode/FlateDecode]`.
