---
id: find-and-run-a-tool
name: Find and run a data tool
description: Use when a task needs typed records (packages, filings, weather, facts) that a bundled data provider returns more reliably than scraped pages.
version: 1
---

# Find and run a data tool

1. Look for a provider: `grep -ril "<a word from the task>" /library | head -20`, or
   `ls /library` and read the category `README.md` files.
2. Read the capability's contract: `cat /library/<category>/<provider>/<capability>.md`. It
   lists every option, which are required, how results are paged, and an example call.
3. Run it with `alexandria_library_read`, giving `calls: [{provider, capability, options}]`. Up
   to ten calls run in one request, and each comes back with `data` or its own `error`.
4. When a call fails with `invalid_options`, read the message: it names the option. Fix the
   call instead of guessing another provider.
5. For more records, repeat the call with the paging options of the contract and the same
   filters.

If no provider covers the data, use web search and scrape.
