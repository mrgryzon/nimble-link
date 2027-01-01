# 0013. Images on the clipboard

- Status: accepted
- Date: 2026-12-31
- Related: M6

## Context

The MVP synced text only. The maintainer asked for images. Phones and PCs that do not know
about images must keep working, and images are much larger than text and are parsed by complex
decoders.

## Options considered

| Option | Pros | Cons |
|---|---|---|
| A new capability `clip.image` | Old peers are never offered an image; no new message or minor version | A second set of grants to negotiate |
| Image types in `clip.text` | Less negotiation | Old peers would get offers they cannot use |
| Convert everything to PNG | One format to receive | Decoders for hostile data in our process; photos grow; a new dependency |
| Pass the bytes on unchanged | Nothing is decoded; both sides hash the same bytes | The receiving apps must handle the format |

## Decision

- A separate capability `clip.image` v1 with `dir`, `sensitive` and `max` (08 §8.2), using the
  existing `ClipOffer` with one representation and the existing pull. Images are never inline.
- PNG, JPEG, WebP and GIF. Only the signature is checked. Nothing on our side decodes or converts
  an image.
- **Text wins:** a copy that offers text is a text copy. Otherwise the first of PNG, JPEG, WebP,
  GIF is taken.
- 20 MiB by default in both directions, hard ceiling 64 MiB; at most one image pull per peer and
  two in all.

## Fallback

If an app cannot paste a received format, the sender's side can offer another type that the source
already provides, or a later capability version adds conversion. If "text wins" picks the wrong
content in common apps, the choice is local to the sender and can change without a protocol change.

## Consequences

- Protocol chapters 04, 05, 07, 08, 09 and 10.
- A hostile image from a paired device reaches the decoders of the app that pastes it (09 §9.3).
- Android (below) syncs images with the default limit of 20 MiB and has no switch of its own: the
  grants of each device decide.

## Android

- **Receiving:** the bytes go unchanged into a file in one folder of the cache, named after the
  item, and onto the clipboard as a `content://` URI of a `FileProvider` that is not exported.
  Only the file of the current clip is kept; a sensitive one is deleted when its time is up, when
  sync is turned off, or at the next start of the service.
- **Sending:** from the clipboard (when it offers no text) or the share menu. Only `content://`
  URIs of other apps are read, with a limit on size (counted while reading) and on time.
- **The Android sender converts what its user copied or shared** to PNG with the system's
  decoder, because Chromium-based Linux apps paste only PNG and HEIC is not carried. PNG and
  animated GIF or WebP go unchanged. If the PNG would be over the limit, or the picture is over
  50 megapixels, JPEG, WebP and GIF go unchanged and anything else becomes a JPEG (made smaller
  to 50 megapixels if need be). Received data is never decoded by us.
