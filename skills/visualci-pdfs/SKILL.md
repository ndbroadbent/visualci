---
name: visualci-pdfs
description: "Compares PDFs a test suite generates (Ruby, Node, Python or anything else) with VisualCI, page by page in one pinned renderer: uploading them, fingerprints, checking fingerprints are stable, and reading page, text and moved-line changes. Use when a project generates PDFs (invoices, reports, statements, labels) and the user wants them checked for visual changes. Not for screenshots."
license: Apache-2.0
metadata:
  docs: https://visualci.com/docs/pdfs.md
---

<!-- Generated from frontend/content/docs/pdfs.md by frontend/scripts/skills.mjs. Edit the page. -->

# PDFs

Send the PDFs your tests generate:

```sh
visualci upload spec/artifacts/pdfs
```

Any test that writes PDFs to a directory works. With the `visualci` gem, RSpec compares each one in the example that made it ([RSpec](https://visualci.com/docs/screenshots/rspec.md)):

```ruby
expect_pdf_to_match_visual('invoice_typical', pdf_path)
```

In Node or Python, write the PDFs to one directory during the tests, named for what they show (`tmp/pdfs/invoice_typical.pdf`), then upload it:

```sh
export VISUALCI_BUILD_ID=$(visualci build create)
npm test            # or: pytest
visualci upload tmp/pdfs
visualci build finalize
```

## One renderer for every run

A Mac and a Linux CI machine rasterize the same PDF differently. So VisualCI renders PDFs itself, with one pinned renderer and its fonts, in a Linux image on its servers. A run on a laptop and a run in CI get the same pixels and the same baseline.

Each project picks:

- the renderer: `pdfbox` (the default) or `mutool`;
- the resolution: 36 to 600 dpi.

Both are on the project's **Settings** tab, or `update_project` over MCP. `--engine pdfbox|mutool` overrides the renderer for some uploads. The renderers run sandboxed, with no network access.

Documents are compared exactly by default: any changed pixel is a change.

## Fingerprints

Before uploading, the CLI fingerprints each PDF by what it draws. The fingerprint leaves out creation dates, document IDs and producer strings, so a regenerated PDF that draws the same thing still matches, and nothing is uploaded, rendered or diffed. (Images are sent by their file's hash alone, but a PDF's bytes change on every run, so it keeps its fingerprint: without it, every PDF would be uploaded every run.)

Each page is fingerprinted too, so pages are matched by content instead of by position. A document that gains a page shows one inserted page, not every later page changed.

`visualci compare-runs <dir1> <dir2>` checks that your PDFs' fingerprints are stable: run your tests twice, then compare the two output directories. It exits 1 when a fingerprint differs, which usually means the PDF draws something that changes on every run, such as the current time.

Embedded fonts count too, apart from the time a font subsetter stamps into each font it saves (the `head` table's modification time and the checksums that follow from it), which the fingerprint leaves out. When `compare-runs` reports PDFs that draw the same but whose embedded fonts still differ, the generator is writing something else that changes into its fonts: set `SOURCE_DATE_EPOCH` (for example `SOURCE_DATE_EPOCH=0`) when you generate them. WeasyPrint, fpdf2 and other tools that subset fonts with fontTools honour it, and so do many other generators for their creation dates.

## What a change looks like

For each changed page, `get_snapshot` (and the web app) shows:

- the base, head and diff images, with changed regions boxed;
- the page's text diff: the renderer extracts each page's text;
- lines that moved to another page, the usual sign of a page-break bug;
- inserted and removed pages, next to an empty slot on the other side.

## When the code under test crashes

A test that crashes doesn't write its PDF, and a snapshot that isn't sent shows as removed. Report the crash under the snapshot's own name instead, with what went wrong:

```sh
visualci fail invoices/acme --message "AttributeError: 'NoneType' object has no attribute 'total'"
```

The build then shows `invoices/acme` as **failed**, with your message beside the last approved version, and the build fails with "1 snapshot failed", as it does for a PDF that never arrived. The last approved version stays the baseline: once the test is fixed, its PDF is compared with that. `--message-file` reads a stack trace from a file. A test helper that writes a manifest adds `{"name": "invoices/acme", "error": "..."}` with no `path`.

## Two PDFs, once

To compare two PDFs without setting anything up, [Compare two PDFs](https://visualci.com/tools/compare-pdfs/) runs the same comparison in your browser, and the files are never uploaded.

This skill is the page https://visualci.com/docs/pdfs.md. All of VisualCI's documentation: https://visualci.com/llms.txt
