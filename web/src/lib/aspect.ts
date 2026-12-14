import { type CSSProperties, type RefObject, useEffect, useState } from 'react'

const sane = (r: number | null | undefined) => (r && Number.isFinite(r) ? Math.min(4, Math.max(0.25, r)) : null)

/**
 * The real aspect ratio of what `video` shows, as a style for the `.player` box
 * (`--ar`). A portrait phone sends 9:16 frames; without this the box stays 16:9
 * and the picture is a thin strip. `loadedmetadata` gives the first size and
 * `resize` fires when it changes mid-stream (the phone was rotated). `seed` (for
 * example the recording's size) is used until the video knows its own size.
 * The ratio starts over when `source` changes.
 */
export function useVideoAspect(
  video: RefObject<HTMLVideoElement | null>,
  source: unknown,
  seed?: number | null,
): CSSProperties | undefined {
  const [ar, setAr] = useState<number | null>(() => sane(seed))

  useEffect(() => {
    setAr(sane(seed))
    const v = video.current
    if (!v) return
    const update = () => {
      if (!v.videoWidth || !v.videoHeight) return
      const next = sane(v.videoWidth / v.videoHeight)
      // Simulcast layers round differently; ignore jitter below 1%.
      setAr((prev) => (prev && next && Math.abs(prev - next) / prev < 0.01 ? prev : next))
    }
    update()
    v.addEventListener('loadedmetadata', update)
    v.addEventListener('resize', update)
    return () => {
      v.removeEventListener('loadedmetadata', update)
      v.removeEventListener('resize', update)
    }
  }, [video, source, seed])

  return ar ? ({ '--ar': ar.toFixed(4) } as CSSProperties) : undefined
}

/** Quality label by the short side: a 720×1280 portrait video is "720p", not "1280p". */
export function qualityLabel(width: number | null | undefined, height: number | null | undefined): string {
  const w = width ?? 0
  const h = height ?? 0
  const short = w > 0 && h > 0 ? Math.min(w, h) : h || w
  return short ? `${short}p` : ''
}
