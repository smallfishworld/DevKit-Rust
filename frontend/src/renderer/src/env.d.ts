import type { DevKitApi } from '../../platform/tauri-bridge'

declare global {
  interface Window {
    api: DevKitApi
  }
}

export {}
