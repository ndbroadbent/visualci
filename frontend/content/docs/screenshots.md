---
title: Screenshots
description: Send browser and mobile screenshots to VisualCI, with a baseline per platform and thresholds for anti-aliasing.
---

VisualCI compares PNG, JPEG and WebP images. Send the screenshots your tests already take, from Playwright, Capybara, Cypress, XCUITest or anything else:

```sh
visualci upload tmp/screenshots
```

Each file's path, relative to the directory you upload, without the extension, is its snapshot name. The CLI sends each image's SHA-256 first, so a file VisualCI already has isn't uploaded again. VisualCI fingerprints new images by their pixels, so a re-encoded screenshot with the same pixels (after a browser upgrade, say) is uploaded once and compares unchanged, without a diff.

## Platforms

Screenshots of the same page differ between browsers, operating systems and devices. Give each its own baseline with a platform tag:

```sh
visualci upload --platform chrome-linux tmp/screenshots/chrome
visualci upload --platform ios-26.1/iphone-16 tmp/screenshots/ios
```

The platform is part of the baseline's key: `signup_form` on `chrome-linux` and `signup_form` on `ios-26.1/iphone-16` are compared separately.

Screenshots are taken on the machine that runs the tests, so a laptop's screenshots won't match CI's pixel for pixel. Compare screenshots from CI with each other.

## Thresholds

By default every pixel must match. Browsers draw text and edges with anti-aliasing that varies slightly between runs, so browser screenshots usually need a threshold:

```sh
visualci upload --threshold 0.1 tmp/screenshots
```

The threshold is the colour difference (0 to 1) below which two pixels count as the same, as in pixelmatch; 0.1 is pixelmatch's default. The project's **Settings** tab has a project-wide threshold, and a setting that skips pixels that look like anti-aliasing (with a threshold above 0).

Screenshots that differ between runs of the same commit show up as changes. [Deterministic screenshots](/docs/screenshots/deterministic/) covers the usual causes (the clock, randomness, fonts, animations, the network) and how to pin each one.

## When the code under test crashes

A test that crashes before its screenshot shows that snapshot as removed. Report the crash under the snapshot's name instead:

```sh
visualci fail checkout/desktop --kind image --message "TimeoutError: waiting for #pay"
```

The build shows `checkout/desktop` as **failed**, with your message beside the last approved screenshot, and the build fails with "1 snapshot failed". The last approved screenshot stays the baseline. A name ending in `.png`, `.jpg` or `.webp` is an image without `--kind`. A test helper that writes a manifest adds `{"name": "checkout/desktop", "kind": "image", "error": "..."}` with no `path`.

## Your test tool

- [Playwright](/docs/screenshots/playwright/)
- [Cypress](/docs/screenshots/cypress/)
- [Mobile apps](/docs/screenshots/mobile/): XCUITest, swift-snapshot-testing, Espresso, Paparazzi, Maestro, Detox and Flutter golden tests
- [RSpec feature specs](/docs/screenshots/rspec/), with the `visualci` gem's helpers for screenshots, PDFs, JSON, HTML and text
