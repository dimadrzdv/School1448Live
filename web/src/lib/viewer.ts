const KEY = 'sl_viewer'
let memoryId: string | null = null

/**
 * Random id of this browser. On a VPS a whole school reaches the site from one address,
 * so archive views are counted per device by this id rather than per address.
 */
export function viewerId(): string {
  try {
    const saved = localStorage.getItem(KEY)
    if (saved && /^[0-9a-f]{32}$/.test(saved)) return saved
  } catch {
    /* storage blocked: keep the id for this page only */
  }
  memoryId ??= randomId()
  try {
    localStorage.setItem(KEY, memoryId)
  } catch {
    /* ignore */
  }
  return memoryId
}

function randomId(): string {
  const bytes = new Uint8Array(16)
  crypto.getRandomValues(bytes)
  return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')
}
