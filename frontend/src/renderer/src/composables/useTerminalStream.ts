import { onMounted, onUnmounted, type Ref } from 'vue'
import { i18n } from '../i18n'
import { ElMessageBox } from 'element-plus'
import type { OutputFrame } from '../../../shared/terminal-stream'

interface TerminalSink {
  write(text: string, done?: () => void): void
  reset(): void
  resync(): void
}

const MAX_COALESCE_CHARS = 256 * 1024

/**
 * ACK only after xterm has parsed the frame, never merely after IPC receipt.
 * Leading-edge writes execute immediately (0ms added latency for interactive typing),
 * while bursts arriving during an in-flight xterm parse are coalesced into a single
 * terminal.write() + single ACK to eliminate main-thread & IPC churn under heavy output.
 */
export function useTerminalStream(tool: string, panelId: string, terminal: Ref<TerminalSink | null>): void {
  let alive = true
  let unsubscribe: Array<() => void> = []

  let inFlight = false
  let pendingChunks: string[] = []
  let pendingChars = 0
  let pendingGen = ''
  let pendingSeq = 0
  let pendingTail: Array<{ generation: string; sequence: number; text: string }> = []
  let pendingAction: 'reset' | 'resync' | null = null

  function ack(generation: string, sequence: number): void {
    if (!alive) return
    void window.api
      .invoke(tool, 'output:ack', panelId, { generation, sequence })
      .catch(() => {})
  }

  function clearQueue(): void {
    pendingChunks = []
    pendingChars = 0
    pendingGen = ''
    pendingSeq = 0
    pendingTail = []
  }

  function promoteTail(): void {
    if (pendingTail.length === 0) return
    const first = pendingTail.shift()!
    pendingGen = first.generation
    pendingSeq = first.sequence
    pendingChunks = [first.text]
    pendingChars = first.text.length
    while (
      pendingTail.length > 0 &&
      pendingTail[0].generation === pendingGen &&
      pendingChars + pendingTail[0].text.length <= MAX_COALESCE_CHARS
    ) {
      const next = pendingTail.shift()!
      pendingChunks.push(next.text)
      pendingChars += next.text.length
      pendingSeq = next.sequence
    }
  }

  function pump(): void {
    if (!alive || inFlight) return
    const sink = terminal.value
    if (!sink) {
      clearQueue()
      pendingAction = null
      return
    }

    // 控制指令（reset/resync）先于新到达的后续帧落地，保持语义顺序
    if (pendingAction) {
      const act = pendingAction
      pendingAction = null
      if (act === 'reset') sink.reset()
      else sink.resync()
    }

    if (pendingChunks.length === 0) return

    const text = pendingChunks.length === 1 ? pendingChunks[0] : pendingChunks.join('')
    const generation = pendingGen
    const sequence = pendingSeq
    pendingChunks = []
    pendingChars = 0
    pendingGen = ''
    pendingSeq = 0
    promoteTail()

    inFlight = true
    sink.write(text, () => {
      inFlight = false
      ack(generation, sequence)
      pump()
    })
  }

  function enqueueData(frame: OutputFrame): void {
    if (!alive) return
    const sink = terminal.value
    if (!sink) return
    if (!frame.text) {
      ack(frame.generation, frame.sequence)
      return
    }

    // 空闲前沿直接写入 xterm（0 额外延迟）
    if (!inFlight && pendingChunks.length === 0 && !pendingAction) {
      inFlight = true
      sink.write(frame.text, () => {
        inFlight = false
        ack(frame.generation, frame.sequence)
        pump()
      })
      return
    }

    if (
      pendingTail.length === 0 &&
      (pendingChunks.length === 0 ||
        (pendingGen === frame.generation && pendingChars + frame.text.length <= MAX_COALESCE_CHARS))
    ) {
      pendingGen = frame.generation
      pendingSeq = frame.sequence
      pendingChunks.push(frame.text)
      pendingChars += frame.text.length
    } else {
      pendingTail.push({
        generation: frame.generation,
        sequence: frame.sequence,
        text: frame.text
      })
    }

    if (!inFlight) pump()
  }

  function enqueueControl(kind: 'reset' | 'resync'): void {
    if (!alive) return
    clearQueue()
    if (!inFlight) {
      pendingAction = null
      if (kind === 'reset') terminal.value?.reset()
      else terminal.value?.resync()
      return
    }
    pendingAction = kind
  }

  onMounted(() => {
    unsubscribe = [
      window.api.on(tool, panelId, 'data', (payload) => {
        enqueueData(payload as OutputFrame)
      }),
      window.api.on(tool, panelId, 'output:reset', () => enqueueControl('reset')),
      window.api.on(tool, panelId, 'output:resync', () => enqueueControl('resync')),
      window.api.on(tool, panelId, 'output:overflow', (payload) => {
        void ElMessageBox.alert(
          (payload as { message: string }).message,
          i18n.global.t('miscUi.termPausedTitle'),
          { type: 'warning' }
        ).catch(() => {})
      })
    ]
  })
  onUnmounted(() => {
    alive = false
    clearQueue()
    pendingAction = null
    unsubscribe.forEach((dispose) => dispose())
  })
}
