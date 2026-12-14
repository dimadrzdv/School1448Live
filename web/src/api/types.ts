export type Category = 'flag' | 'concert' | 'other'

export type StreamStatus = 'scheduled' | 'live' | 'reconnecting' | 'ended'

export interface StreamInfo {
  id: string
  title: string
  description: string
  category: Category
  status: StreamStatus
  scheduledAt: number | null
  startedAt: number | null
  endedAt: number | null
  viewers: number
  posterUrl: string | null
  recordingId: string | null
}

export type RecordingStatus = 'recording' | 'processing' | 'ready' | 'failed'

export interface Recording {
  id: string
  streamId: string | null
  title: string
  description: string
  category: Category
  status: RecordingStatus
  hidden: boolean
  recordedAt: number
  durationMs: number | null
  width: number | null
  height: number | null
  thumbnailUrl: string | null
  playlistUrl: string | null
  qualities: number[]
  views: number
  error: string | null
}

export interface RecordingPage {
  items: Recording[]
  total: number
  years?: number[]
}

export interface StreamInput {
  title: string
  description: string
  category: Category
  scheduledAt: number | null
}

export interface RoomStats {
  streamId: string
  publisherConnected: boolean
  /** The phone sends over ICE-TCP: its network blocks UDP to the media port. */
  publisherTcp: boolean
  viewers: number
  lanViewers: number
  /** Viewers receiving over ICE-TCP. */
  tcpViewers: number
  /** Viewers behind the same public address as the phone (on a VPS: watching from school). */
  phoneNetworkViewers: number
  egressBps: number
  layers: { layer: number; bitrate: number; viewers: number }[]
  videoCodec: string | null
}

export interface ServerStatus {
  rooms: RoomStats[]
  pendingJobs: number
  egressLimitBps: number
  /** Free space for recordings; null if the server cannot tell. */
  diskFreeBytes: number | null
  diskTotalBytes: number | null
  /** Below this the page warns (about three hours of recording). */
  diskLowBytes: number
}

export type LayerPref = 'auto' | 'low' | 'mid' | 'high'
