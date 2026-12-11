export interface Status {
  dirty_bytes: number
  cache_only_objects: number
  cache_only_bytes: number
  locations_total: number
  locations_online: number
  capacity_total: number
  capacity_free: number
  db_path: string
}
export interface Location {
  name: string
  driver: string
  intent: 'enabled' | 'read-only' | 'offline' | 'draining'
  tags: Record<string, string>
  online: boolean
  attached: boolean
  replicas: number
  only_copy: number
  pending_deletes: number
  total: number | null
  free: number | null
  error: string | null
}
export interface MountsInfo {
  supported: boolean
  allowed: boolean
  platform: 'linux' | 'macos' | 'windows'
  host: string
  mounts: { mountpoint: string; subtree: string; read_only: boolean }[]
  free_drives: string[]
}
export interface Browse {
  path: string
  parent: string | null
  dirs: string[]
  empty: boolean
}
export interface Entry {
  name: string
  kind: 'file' | 'dir' | 'symlink' | 'special'
  length: number
  mtime: number
}
export interface Listing {
  entry: Entry
  entries: Entry[]
}

export async function api<T = unknown>(path: string, init: RequestInit = {}): Promise<T> {
  const r = await fetch(path, {
    ...init,
    headers: { 'X-Requested-With': 'filestore', ...(init.headers ?? {}) },
  })
  const isJson = (r.headers.get('content-type') ?? '').includes('json')
  const body = isJson ? await r.json() : null
  if (!r.ok) throw new Error(body?.error ?? r.statusText)
  return body as T
}

export const post = <T = unknown>(path: string, q: Record<string, string | number> = {}, body?: BodyInit) =>
  api<T>(path + '?' + new URLSearchParams(Object.entries(q).map(([k, v]) => [k, String(v)])), {
    method: 'POST',
    body,
  })

export function size(n: number | null | undefined): string {
  if (n == null) return '未知'
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB']
  let i = 0
  let v = Number(n)
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i++
  }
  return (i ? v.toFixed(1) : String(v)) + ' ' + units[i]
}
