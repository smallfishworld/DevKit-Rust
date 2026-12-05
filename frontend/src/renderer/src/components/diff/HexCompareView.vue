<script setup lang="ts">
/**
 * 十六进制对比（对标 Beyond Compare Hex Compare + 嵌入式固件分析）：
 * - 支持固定 16 字节硬偏移（none）与字节级动态对齐（fast，解决增删字节导致的后续全红错位）
 * - 等高虚拟滚动（支持大固件文件，不再强制隐藏相同行，提供「只看差异」开关）
 * - 上/下一处差异导航 + GoTo 偏移跳转（支持 0x... / 十进制）
 * - 点击任意字节激活底部嵌入式 Data Inspector（支持大/小端、Int8/16/32、UInt8/16/32、Float32、Binary、ASCII）
 * - 双击任意字节就地编辑 2 位十六进制值 + 保存写回原文件
 */
import { computed, onMounted, ref, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { usePanelMessage } from '@renderer/composables/panelOverlays'
import { ArrowDown, ArrowUp, FolderOpened } from '@element-plus/icons-vue'
import type { DiffEncoding, HexAlignMode, HexDiffRes, HexRow } from '../../../../shared/diff'
import { bytesToHex, hexDiff, hexToBytes, inspectBytes, type ByteInspection } from '../../../../shared/hexdiff'
import { ENCODINGS, useDiff } from '../../composables/useDiff'
import { useDropSides } from '../../composables/useDiffDrop'

const ElMessage = usePanelMessage()
const { t } = useI18n()

const emit = defineEmits<{
  (e: 'updateTitle', title: string): void
}>()

const props = defineProps<{
  pending?: { left: string; right: string; hex: boolean; seq: number } | null
}>()

const { pickFile, readFile, writeHex } = useDiff()

const enc = ref<DiffEncoding>('auto')
const alignMode = ref<HexAlignMode>('fast')
const onlyDiff = ref(false)
const leftPath = ref('')
const rightPath = ref('')
const leftBinary = ref(false)
const rightBinary = ref(false)
const leftRaw = ref<number[]>([])
const rightRaw = ref<number[]>([])
const dirty = ref(false)
const result = shallowRef<HexDiffRes | null>(null)
const busy = ref(false)

// ---------- 偏移跳转 & 差异行导航 ----------
const gotoInput = ref('')
const curDiffIdx = ref(0)

const shownRows = computed<HexRow[]>(() => {
  if (!result.value) return []
  if (!onlyDiff.value) return result.value.rows
  return result.value.rows.filter((r) => r.type !== 'same')
})

const diffRowIndices = computed<number[]>(() => {
  const out: number[] = []
  shownRows.value.forEach((r, idx) => {
    if (r.type !== 'same') out.push(idx)
  })
  return out
})

// ---------- 虚拟滚动 ----------
const ROW_H = 24
const OVERSCAN = 14
const hexBox = ref<HTMLElement | null>(null)
const scrollTop = ref(0)
const viewportH = ref(420)

const totalH = computed(() => shownRows.value.length * ROW_H)
const visStart = computed(() => Math.max(0, Math.floor(scrollTop.value / ROW_H) - OVERSCAN))
const visEnd = computed(() =>
  Math.min(shownRows.value.length, Math.ceil((scrollTop.value + viewportH.value) / ROW_H) + OVERSCAN)
)
const visRows = computed(() => shownRows.value.slice(visStart.value, visEnd.value))
const offsetY = computed(() => visStart.value * ROW_H)

function onHexScroll(): void {
  const box = hexBox.value
  if (!box) return
  scrollTop.value = box.scrollTop
  if (box.clientHeight > 0) viewportH.value = box.clientHeight
}

function scrollToRow(idx: number): void {
  const box = hexBox.value
  if (!box || idx < 0 || idx >= shownRows.value.length) return
  const top = Math.max(0, idx * ROW_H - Math.floor(box.clientHeight / 2) + ROW_H)
  box.scrollTop = top
  scrollTop.value = top
}

function navDiff(delta: number): void {
  const list = diffRowIndices.value
  if (!list.length) return
  curDiffIdx.value = (curDiffIdx.value + delta + list.length) % list.length
  scrollToRow(list[curDiffIdx.value])
}

function jumpToOffset(): void {
  const raw = gotoInput.value.trim()
  if (!raw || !shownRows.value.length) return
  const target = raw.toLowerCase().startsWith('0x') ? parseInt(raw, 16) : parseInt(raw, 10)
  if (Number.isNaN(target) || target < 0) return
  const idx = shownRows.value.findIndex((r) => r.offset >= target)
  scrollToRow(idx >= 0 ? idx : shownRows.value.length - 1)
}

// ---------- 嵌入式 Data Inspector & 字节编辑 ----------
const littleEndian = ref(true)
const selectedByte = ref<{ side: 'left' | 'right'; offset: number } | null>(null)
const editingByte = ref<{ side: 'left' | 'right'; offset: number } | null>(null)
const editDraft = ref('')

function resolveRawOffset(row: HexRow, side: 'left' | 'right', colIdx: number): number {
  const base = side === 'left' ? (row.leftOffset ?? row.offset) : (row.rightOffset ?? row.offset)
  const arr = side === 'left' ? row.leftBytes : row.rightBytes
  if (arr[colIdx] < 0) return -1
  let validBefore = 0
  for (let k = 0; k < colIdx; k += 1) {
    if (arr[k] >= 0) validBefore += 1
  }
  return base + validBefore
}

function selectByte(row: HexRow, side: 'left' | 'right', colIdx: number): void {
  const off = resolveRawOffset(row, side, colIdx)
  if (off < 0) return
  selectedByte.value = { side, offset: off }
}

const inspection = computed<ByteInspection | null>(() => {
  const sel = selectedByte.value
  if (!sel) return null
  const raw = sel.side === 'left' ? leftRaw.value : rightRaw.value
  return inspectBytes(raw, sel.offset, littleEndian.value)
})

function startEditByte(row: HexRow, side: 'left' | 'right', colIdx: number): void {
  const off = resolveRawOffset(row, side, colIdx)
  if (off < 0) return
  const raw = side === 'left' ? leftRaw.value : rightRaw.value
  if (off >= raw.length) return
  selectedByte.value = { side, offset: off }
  editingByte.value = { side, offset: off }
  editDraft.value = raw[off].toString(16).padStart(2, '0').toUpperCase()
}

function commitEditByte(): void {
  const ed = editingByte.value
  if (!ed) return
  editingByte.value = null
  const clean = editDraft.value.trim()
  if (!/^[0-9a-fA-F]{1,2}$/.test(clean)) return
  const val = parseInt(clean, 16) & 0xff
  const arr = ed.side === 'left' ? [...leftRaw.value] : [...rightRaw.value]
  if (arr[ed.offset] === val) return
  arr[ed.offset] = val
  if (ed.side === 'left') leftRaw.value = arr
  else rightRaw.value = arr
  dirty.value = true
  recompute()
}

async function saveHex(): Promise<void> {
  if (!dirty.value) return
  const jobs: Promise<{ ok: boolean; error?: string }>[] = []
  if (leftPath.value) jobs.push(writeHex({ path: leftPath.value, hex: bytesToHex(leftRaw.value) }))
  if (rightPath.value) jobs.push(writeHex({ path: rightPath.value, hex: bytesToHex(rightRaw.value) }))
  if (!jobs.length) return
  const res = await Promise.all(jobs)
  const failed = res.filter((x) => !x.ok)
  if (failed.length) {
    ElMessage.error(t('diffUi.saveFailed', { error: failed[0].error ?? '' }))
    return
  }
  dirty.value = false
  ElMessage.success(t('diffUi.savedToFile'))
}

function recompute(): void {
  result.value = hexDiff({
    leftHex: bytesToHex(leftRaw.value),
    rightHex: bytesToHex(rightRaw.value),
    align: alignMode.value
  })
  curDiffIdx.value = 0
}

watch(alignMode, () => {
  if (result.value) recompute()
})

// ---------- pending 消费 ----------
let lastSeq = -1
function consumePending(): void {
  const p = props.pending
  if (!p || p.seq === lastSeq || !p.hex) return
  lastSeq = p.seq
  leftPath.value = p.left
  rightPath.value = p.right
  leftBinary.value = false
  rightBinary.value = false
  void run()
}
watch(
  () => props.pending,
  () => consumePending()
)
onMounted(() => consumePending())

async function open(side: 'left' | 'right'): Promise<void> {
  const picked = await pickFile(side === 'left' ? t('diffUi.pickLeftBinary') : t('diffUi.pickRightBinary'))
  if (!picked.ok) return
  const ok = await openFromPath(side, picked.path!)
  if (ok) result.value = null
}

async function openFromPath(side: 'left' | 'right', p: string): Promise<boolean> {
  const res = await readFile({ path: p, encoding: enc.value })
  if (!res.ok) {
    ElMessage.warning(t('diffUi.readFailed', { error: res.error ?? '' }))
    return false
  }
  if (side === 'left') {
    leftPath.value = p
    leftBinary.value = res.kind === 'binary'
  } else {
    rightPath.value = p
    rightBinary.value = res.kind === 'binary'
  }
  return true
}

async function onPathInput(side: 'left' | 'right'): Promise<void> {
  const p = side === 'left' ? leftPath.value.trim() : rightPath.value.trim()
  if (!p) return
  const ok = await openFromPath(side, p)
  if (ok) result.value = null
}

function swapSides(): void {
  ;[leftPath.value, rightPath.value] = [rightPath.value, leftPath.value]
  ;[leftRaw.value, rightRaw.value] = [rightRaw.value, leftRaw.value]
  ;[leftBinary.value, rightBinary.value] = [rightBinary.value, leftBinary.value]
  selectedByte.value = null
  if (result.value) recompute()
}

const { overLeft, overRight, onDragOver: onDropOver, onDragLeave, onDrop: onDropFiles } = useDropSides(
  async (side, paths) => {
    const ok1 = await openFromPath(side, paths[0])
    let ok2 = true
    if (paths.length > 1) ok2 = await openFromPath(side === 'left' ? 'right' : 'left', paths[1])
    if (ok1 && ok2) void run()
  }
)

async function run(): Promise<void> {
  if (busy.value || !leftPath.value || !rightPath.value) {
    if (!leftPath.value || !rightPath.value) ElMessage.info(t('diffUi.openBothFilesFirst'))
    return
  }
  busy.value = true
  try {
    const [l, r] = await Promise.all([
      readFile({ path: leftPath.value, encoding: enc.value }),
      readFile({ path: rightPath.value, encoding: enc.value })
    ])
    if (!l.ok || !r.ok) {
      ElMessage.warning(t('diffUi.readFailed', { error: (!l.ok ? l.error : r.error) ?? '' }))
      return
    }
    leftRaw.value = hexToBytes(l.hex ?? '')
    rightRaw.value = hexToBytes(r.hex ?? '')
    dirty.value = false
    selectedByte.value = null
    const base = (p: string) => p.replace(/[\\/]+$/, '').split(/[\\/]/).pop() || p
    emit('updateTitle', `${base(leftPath.value)} ⇄ ${base(rightPath.value)}`)
    recompute()
  } catch (err) {
    ElMessage.warning(t('diffUi.compareFailed', { error: err instanceof Error ? err.message : String(err) }))
  } finally {
    busy.value = false
  }
}

function byteClass(lb: number, rb: number): string {
  if (lb < 0) return 'no-left'
  if (rb < 0) return 'no-right'
  return lb === rb ? 'same' : 'diff'
}

function asc(b: number): string {
  if (b < 0 || b < 32 || b > 126) return '·'
  return String.fromCharCode(b)
}
</script>

<template>
  <div class="bc-hex-root">
    <div class="opts-row bc-toolbar">
      <el-select v-model="enc" size="small" style="width: 160px">
        <el-option v-for="e in ENCODINGS" :key="e.value" :value="e.value" :label="e.label" />
      </el-select>
      <el-select v-model="alignMode" size="small" style="width: 150px">
        <el-option value="fast" :label="t('diffUi.hexAlignFast')" />
        <el-option value="none" :label="t('diffUi.hexAlignNone')" />
      </el-select>
      <el-button type="primary" size="small" :loading="busy" @click="run">{{ t('diffUi.compare') }}</el-button>
      <template v-if="result">
        <el-checkbox v-model="onlyDiff" size="small">{{ t('diffUi.onlyDiff') }}</el-checkbox>
        <el-divider direction="vertical" />
        <el-button size="small" text :icon="ArrowUp" :disabled="!diffRowIndices.length" @click="navDiff(-1)" />
        <el-button size="small" text :icon="ArrowDown" :disabled="!diffRowIndices.length" @click="navDiff(1)" />
        <el-input
          v-model="gotoInput"
          size="small"
          class="mono"
          style="width: 110px"
          :placeholder="t('diffUi.hexGotoPlaceholder')"
          @keydown.enter="jumpToOffset"
        />
        <el-button size="small" text :type="dirty ? 'primary' : 'default'" :disabled="!dirty" @click="saveHex">
          {{ t('diffUi.save') }}{{ dirty ? '*' : '' }}
        </el-button>
      </template>
    </div>

    <div v-if="leftBinary || rightBinary" class="hint warn">{{ t('diffUi.binaryHexOk') }}</div>

    <!-- 一体化分栏路径头（与下方偏移列/左栏/中线/右栏贯通） -->
    <div class="path-row mono">
      <span class="h-off-pad">HEX</span>
      <div class="pane-hdr" :class="{ 'drop-over': overLeft }">
        <span class="pane-badge">L</span>
        <el-input
          v-model="leftPath"
          size="small"
          class="path-input"
          :placeholder="t('diffUi.leftFilePlaceholder')"
          clearable
          @change="onPathInput('left')"
          @dragover="onDropOver('left', $event)"
          @dragleave="onDragLeave('left')"
          @drop="onDropFiles('left', $event)"
        />
        <button class="hdr-ico-btn" :title="t('diffUi.pickLeftBinary')" @click="open('left')">
          <el-icon><FolderOpened /></el-icon>
        </button>
      </div>
      <span class="hdr-gap-cap">
        <button class="swap-btn" :title="t('diffUi.swapSides')" @click="swapSides">⇄</button>
      </span>
      <div class="pane-hdr" :class="{ 'drop-over': overRight }">
        <span class="pane-badge">R</span>
        <el-input
          v-model="rightPath"
          size="small"
          class="path-input"
          :placeholder="t('diffUi.rightFilePlaceholder')"
          clearable
          @change="onPathInput('right')"
          @dragover="onDropOver('right', $event)"
          @dragleave="onDragLeave('right')"
          @drop="onDropFiles('right', $event)"
        />
        <button class="hdr-ico-btn" :title="t('diffUi.pickRightBinary')" @click="open('right')">
          <el-icon><FolderOpened /></el-icon>
        </button>
      </div>
    </div>

    <div v-if="result" class="stats-row">
      <span class="hint">{{ t('diffUi.hexSizes', { left: result.leftSize, right: result.rightSize }) }}</span>
      <el-tag v-if="result.identical" type="success" size="small">{{ t('diffUi.identical') }}</el-tag>
      <el-tag v-else type="danger" size="small">{{ t('diffUi.diffBytes', { count: result.diffCount }) }}</el-tag>
      <span class="hint">{{ t('diffUi.hexEditHint') }}</span>
    </div>

    <div v-if="result" class="hex-box mono">
      <div class="hex-head">
        <span class="h-off">{{ t('diffUi.offset') }}</span>
        <span class="h-pane-hdr">
          <span class="h-side">{{ t('diffUi.leftSide') }}</span>
          <span class="h-asc">ASCII</span>
        </span>
        <span class="h-mid-sep" />
        <span class="h-pane-hdr">
          <span class="h-side">{{ t('diffUi.rightSide') }}</span>
          <span class="h-asc">ASCII</span>
        </span>
      </div>
      <div ref="hexBox" class="hex-scroll" @scroll.passive="onHexScroll">
        <div v-if="shownRows.length === 0" class="hint" style="padding: 8px">{{ t('diffUi.empty') }}</div>
        <div v-else class="v-spacer" :style="{ height: `${totalH}px` }">
          <div class="v-window" :style="{ transform: `translateY(${offsetY}px)` }">
            <div v-for="(r, idx) in visRows" :key="visStart + idx" class="hex-row">
              <span class="h-off">{{ r.offset.toString(16).padStart(8, '0') }}</span>
              <span class="h-pane">
                <span class="h-bytes">
                  <template v-for="(b, j) in r.leftBytes" :key="'l' + j">
                    <input
                      v-if="editingByte && editingByte.side === 'left' && editingByte.offset === resolveRawOffset(r, 'left', j)"
                      v-model="editDraft"
                      class="byte-input"
                      maxlength="2"
                      @keydown.enter.prevent="commitEditByte"
                      @keydown.esc.prevent="editingByte = null"
                      @blur="commitEditByte"
                    />
                    <span
                      v-else
                      :class="[
                        'byte',
                        byteClass(b, r.rightBytes[j] ?? -1),
                        b < 0 ? 'dash' : '',
                        selectedByte?.side === 'left' && selectedByte.offset === resolveRawOffset(r, 'left', j) ? 'sel' : ''
                      ]"
                      :title="b < 0 ? t('diffUi.missingByte') : `0x${b.toString(16).toUpperCase()}`"
                      @click="selectByte(r, 'left', j)"
                      @dblclick="startEditByte(r, 'left', j)"
                    >{{ b < 0 ? '--' : b.toString(16).padStart(2, '0').toUpperCase() }}</span>
                  </template>
                </span>
                <span class="h-asc">{{ r.leftBytes.map(asc).join('') }}</span>
              </span>
              <span class="h-mid-sep" />
              <span class="h-pane">
                <span class="h-bytes">
                  <template v-for="(b, j) in r.rightBytes" :key="'r' + j">
                    <input
                      v-if="editingByte && editingByte.side === 'right' && editingByte.offset === resolveRawOffset(r, 'right', j)"
                      v-model="editDraft"
                      class="byte-input"
                      maxlength="2"
                      @keydown.enter.prevent="commitEditByte"
                      @keydown.esc.prevent="editingByte = null"
                      @blur="commitEditByte"
                    />
                    <span
                      v-else
                      :class="[
                        'byte',
                        byteClass(r.leftBytes[j] ?? -1, b),
                        b < 0 ? 'dash' : '',
                        selectedByte?.side === 'right' && selectedByte.offset === resolveRawOffset(r, 'right', j) ? 'sel' : ''
                      ]"
                      :title="b < 0 ? t('diffUi.missingByte') : `0x${b.toString(16).toUpperCase()}`"
                      @click="selectByte(r, 'right', j)"
                      @dblclick="startEditByte(r, 'right', j)"
                    >{{ b < 0 ? '--' : b.toString(16).padStart(2, '0').toUpperCase() }}</span>
                  </template>
                </span>
                <span class="h-asc">{{ r.rightBytes.map(asc).join('') }}</span>
              </span>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- 嵌入式 Data Inspector 底栏 -->
    <div v-if="result && inspection" class="inspector mono">
      <div class="ins-head">
        <span>
          {{ t('diffUi.hexInspector') }} ·
          {{ selectedByte?.side === 'left' ? t('diffUi.leftSide') : t('diffUi.rightSide') }}
          @ 0x{{ inspection.offset.toString(16).padStart(8, '0').toUpperCase() }}
        </span>
        <el-radio-group v-model="littleEndian" size="small">
          <el-radio-button :value="true">Little-Endian</el-radio-button>
          <el-radio-button :value="false">Big-Endian</el-radio-button>
        </el-radio-group>
      </div>
      <div class="ins-grid">
        <span><b>Hex:</b> {{ inspection.hex }}</span>
        <span><b>Bin:</b> {{ inspection.bin }}</span>
        <span><b>ASCII:</b> {{ inspection.ascii }}</span>
        <span><b>UInt8:</b> {{ inspection.u8 }}</span>
        <span><b>Int8:</b> {{ inspection.i8 }}</span>
        <span><b>UInt16:</b> {{ inspection.u16 ?? '—' }}</span>
        <span><b>Int16:</b> {{ inspection.i16 ?? '—' }}</span>
        <span><b>UInt32:</b> {{ inspection.u32 ?? '—' }}</span>
        <span><b>Int32:</b> {{ inspection.i32 ?? '—' }}</span>
        <span><b>Float32:</b> {{ inspection.f32 ?? '—' }}</span>
      </div>
    </div>
  </div>
</template>

<style scoped>
.bc-hex-root {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  overflow: hidden;
}
.bc-toolbar {
  padding: 5px 8px;
  background: var(--el-fill-color-lighter);
  border-bottom: 1px solid var(--el-border-color-lighter);
  margin-bottom: 0 !important;
  flex-shrink: 0;
}
.opts-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.path-row {
  display: grid;
  grid-template-columns: 76px minmax(0, 1fr) 28px minmax(0, 1fr);
  align-items: stretch;
  gap: 0;
  block-size: 30px;
  font-size: 12px;
  padding-inline: 8px;
  background: var(--el-fill-color-extra-light);
  border-block-end: 1px solid var(--el-border-color-lighter);
  overflow-y: auto;
  scrollbar-gutter: stable;
  scrollbar-width: thin;
  flex-shrink: 0;
}
.h-off-pad {
  display: flex;
  align-items: center;
  font-size: 10px;
  font-weight: 700;
  color: var(--el-text-color-placeholder);
  letter-spacing: 0.5px;
  user-select: none;
}
.hdr-gap-cap {
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--el-fill-color-lighter);
  border-inline: 1px solid var(--el-border-color-lighter);
  box-sizing: border-box;
}
.pane-hdr {
  display: flex;
  align-items: center;
  gap: 4px;
  min-inline-size: 0;
  padding-inline: 6px 4px;
  transition: background-color 0.15s ease;
}
.pane-hdr:focus-within {
  background: var(--el-bg-color);
}
.pane-hdr.drop-over {
  background: var(--el-color-primary-light-9);
  box-shadow: inset 0 0 0 1px var(--el-color-primary);
}
.pane-badge {
  flex: 0 0 18px;
  block-size: 18px;
  line-height: 18px;
  text-align: center;
  border-radius: 3px;
  font-family: var(--font-mono);
  font-size: 10px;
  font-weight: 700;
  color: var(--el-text-color-secondary);
  background: var(--el-fill-color);
  user-select: none;
}
.hdr-ico-btn,
.swap-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  inline-size: 22px;
  block-size: 22px;
  padding: 0;
  border: none;
  border-radius: 4px;
  background: transparent;
  color: var(--el-text-color-secondary);
  cursor: pointer;
  font-size: 13px;
  flex-shrink: 0;
}
.hdr-ico-btn:hover,
.swap-btn:hover {
  background: var(--el-fill-color-dark);
  color: var(--el-text-color-primary);
}
.path-input {
  flex: 1 1 0;
  min-inline-size: 0;
  font-family: var(--font-mono);
  font-size: 12px;
}
.path-input :deep(.el-input__wrapper) {
  background: transparent;
  box-shadow: none !important;
  padding-inline: 4px;
}
.path-input :deep(.el-input__inner) {
  height: 24px;
  line-height: 24px;
  font-size: 12px;
}
.mono {
  font-family: var(--font-mono);
}
.hint {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.warn {
  color: var(--el-color-warning);
  padding: 2px 8px;
}
.stats-row {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 4px 8px;
  background: var(--el-fill-color-darker);
  border-block-end: 1px solid var(--el-border-color-lighter);
  flex-wrap: wrap;
  flex-shrink: 0;
}
.hex-box {
  flex: 1 1 0;
  min-block-size: 160px;
  display: flex;
  flex-direction: column;
  background: var(--el-bg-color-page);
  font-size: 12px;
  color: var(--el-text-color-regular);
  overflow: clip;
}
.hex-head {
  display: grid;
  grid-template-columns: 76px minmax(0, 1fr) 28px minmax(0, 1fr);
  align-items: center;
  padding-block: 4px;
  padding-inline: 8px;
  background: var(--el-bg-color-overlay);
  border-block-end: 1px solid var(--el-border-color-lighter);
  overflow-y: auto;
  scrollbar-gutter: stable;
  scrollbar-width: thin;
  flex-shrink: 0;
}
.hex-scroll {
  flex: 1 1 0;
  min-block-size: 0;
  overflow-y: auto;
  overflow-x: auto;
  scrollbar-gutter: stable;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: rgba(144, 147, 153, 0.45) transparent;
  padding-inline: 8px;
}
.v-spacer {
  position: relative;
}
.v-window {
  position: absolute;
  inset-block-start: 0;
  inset-inline: 0;
}
.hex-row {
  display: grid;
  grid-template-columns: 76px minmax(0, 1fr) 28px minmax(0, 1fr);
  align-items: center;
  block-size: 24px;
  line-height: 24px;
}
.h-off {
  color: var(--el-text-color-secondary);
}
.h-pane-hdr,
.h-pane {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  min-inline-size: 0;
  padding-inline: 6px;
}
.h-mid-sep {
  justify-self: center;
  inline-size: 1px;
  block-size: 100%;
  background: var(--el-border-color-lighter);
}
.h-side {
  color: var(--el-text-color-secondary);
}
.h-asc {
  flex: 0 0 128px;
  color: var(--el-text-color-secondary);
  letter-spacing: 1px;
  white-space: pre;
  text-align: end;
}
.h-bytes {
  white-space: nowrap;
}
.byte {
  display: inline-block;
  width: 17px;
  text-align: center;
  cursor: pointer;
}
.byte.sel {
  outline: 1px solid var(--el-color-primary);
  border-radius: 2px;
}
.byte-input {
  width: 22px;
  height: 20px;
  padding: 0;
  border: 1px solid var(--el-color-primary);
  background: var(--el-bg-color);
  color: var(--el-text-color-primary);
  font-family: var(--font-mono);
  font-size: 12px;
  text-align: center;
}
.byte.same {
  color: var(--el-color-success);
}
.byte.diff {
  color: var(--dk-st-differ);
  background: var(--dk-del-seg);
  border-radius: 2px;
}
.byte.no-left {
  color: var(--dk-st-only-left);
  background: rgba(123, 163, 204, 0.16);
  border-radius: 2px;
}
.byte.no-right {
  color: var(--dk-st-only-right);
  background: rgba(223, 173, 114, 0.16);
  border-radius: 2px;
}
.byte.dash {
  color: var(--el-text-color-placeholder);
  background: transparent;
  cursor: default;
}
.hex-row:hover {
  background: var(--el-fill-color-light);
}
.inspector {
  margin-top: 8px;
  border: 1px solid var(--el-border-color-lighter);
  border-radius: 6px;
  background: var(--el-fill-color-blank);
  padding: 6px 10px;
  font-size: 12px;
}
.ins-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 6px;
  color: var(--el-text-color-secondary);
}
.ins-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(150px, 1fr));
  gap: 4px 12px;
}
</style>
