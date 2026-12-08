<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { Coin, Download, Refresh, Search, TopRight } from '@element-plus/icons-vue'
import { usePanelMessageBox } from '@renderer/composables/panelOverlays'
import { useTabStore } from '@renderer/stores/tabs'
import { pluginRequest, useDevicePlugins } from '@renderer/stores/devicePlugins'
import { TOOLS } from '@renderer/tools/registry'
import type { PluginDescriptor, PluginInstance, PluginSource, PluginSourceEntry } from '../../../shared/plugins'
import { satisfiesMinVersion } from '../../../../packages/plugin-sdk/src/manifest'
import DevicePluginEditor from './DevicePluginEditor.vue'
import ExtensionSources from './ExtensionSources.vue'

const ElMessageBox = usePanelMessageBox()
const { t } = useI18n()

const tabs = useTabStore()
const plugins = useDevicePlugins()
const kind = ref<'all' | 'builtin' | 'plugin'>('all')
const query = ref('')
const selected = ref('')
const sourcesOpen = ref(false)
const busy = ref(false)
const refreshingSources = ref(false)
const error = ref('')
const editorOpen = ref(false)
const editing = ref<PluginInstance>()
const editingPlugin = ref<PluginDescriptor>()
const builtins = TOOLS.filter((tool) => tool.ready && !tool.devOnly)

interface CatalogItem {
  key: string
  name: string
  icon: string
  searchText: string
  plugin?: PluginDescriptor
  tool?: (typeof builtins)[number]
  remote?: { source: PluginSource; entry: PluginSourceEntry }
}

const remoteEntries = computed(() => {
  const installedIds = new Set(plugins.plugins.map((p) => p.id))
  const seen = new Set<string>()
  const list: Array<{ source: PluginSource; entry: PluginSourceEntry }> = []
  for (const source of plugins.sources) {
    if (!source.enabled) continue
    for (const entry of source.entries) {
      if (installedIds.has(entry.id) || seen.has(entry.id)) continue
      seen.add(entry.id)
      list.push({ source, entry })
    }
  }
  return list
})

const visibleTools = computed<CatalogItem[]>(() => {
  const items: CatalogItem[] = [
    ...(kind.value === 'builtin' ? [] : plugins.plugins.map((plugin) => ({
      key: 'plugin:' + plugin.id,
      name: plugin.name,
      icon: 'Box',
      searchText: `${plugin.name} ${plugin.id} ${plugin.description ?? ''} ${(plugin.transports ?? []).join(' ')}`.toLowerCase(),
      plugin
    }))),
    ...(kind.value === 'builtin' ? [] : remoteEntries.value.map(({ source, entry }) => ({
      key: 'remote:' + entry.id,
      name: entry.name,
      icon: 'Download',
      searchText: `${entry.name} ${entry.id} ${source.name} ${(entry.transports ?? []).join(' ')}`.toLowerCase(),
      remote: { source, entry }
    }))),
    ...(kind.value === 'plugin' ? [] : builtins.map((tool) => ({
      key: 'builtin:' + tool.id,
      name: tool.name,
      icon: tool.icon,
      searchText: `${tool.name} ${tool.id} ${tool.description}`.toLowerCase(),
      tool
    })))
  ]
  const q = query.value.trim().toLowerCase()
  if (!q) return items
  return items.filter((item) => item.searchText.includes(q))
})

const total = computed(() => plugins.plugins.length + remoteEntries.value.length + builtins.length)
const instanceCount = (pluginId: string): number => plugins.instances.filter((item) => item.pluginId === pluginId).length
const detail = computed(() => visibleTools.value.find((item) => item.key === selected.value) ?? visibleTools.value[0])
const instances = computed(() => plugins.instances.filter((instance) => instance.pluginId === detail.value?.plugin?.id))

function isCompatible(entry: PluginSourceEntry): boolean {
  if (!entry.minHostVersion || !plugins.hostVersion) return true
  return satisfiesMinVersion(plugins.hostVersion, entry.minHostVersion)
}

async function refreshOnlineSources(): Promise<void> {
  if (refreshingSources.value) return
  refreshingSources.value = true
  error.value = ''
  try {
    await plugins.sourceAction('sources:refresh', {})
  } catch (e) {
    error.value = (e as Error).message
  } finally {
    refreshingSources.value = false
  }
}

onMounted(() => {
  void (async () => {
    await plugins.refresh()
    if (!plugins.sources.length) {
      await plugins.sourceAction('sources:list').catch(() => {})
    }
    const needsAutoRefresh = plugins.sources.some((s) => s.enabled && !s.refreshedAt)
    if (needsAutoRefresh) {
      await refreshOnlineSources()
    }
  })()
})

function binding(instance: PluginInstance) {
  const status = plugins.statuses.find((row) => row.bound && row.instanceId === instance.id)
  return status && tabs.sessionById(status.panelId)
}

function instanceState(instance: PluginInstance): string {
  const status = plugins.statuses.find((row) => row.instanceId === instance.id)
  if (status?.state === 'error') return t('extCenter.stateError')
  if (!status?.bound) return instance.enabled ? t('extCenter.stateUnbound') : t('extCenter.stateDisabled')
  const stage = status.state === 'running' ? t('extCenter.stageRunning') : status.state === 'starting' ? t('extCenter.stageStarting') : instance.autoEnabled ? t('extCenter.stageListening') : t('extCenter.stageIdle')
  return t('extCenter.boundState', { title: binding(instance)?.title ?? t('extCenter.serialSession'), stage })
}

function edit(plugin: PluginDescriptor, instance?: PluginInstance): void {
  editingPlugin.value = plugin
  editing.value = instance
  editorOpen.value = true
}

async function removeInstance(plugin: PluginDescriptor, instance: PluginInstance): Promise<void> {
  try {
    await ElMessageBox.confirm(t('extCenter.deleteInstanceConfirm', { label: instance.label }), t('extCenter.deleteInstanceTitle'), {
      type: 'warning', confirmButtonText: t('extCenter.delete'), cancelButtonText: t('extCenter.cancel')
    })
  } catch { return }
  busy.value = true
  error.value = ''
  try {
    await pluginRequest('instance:delete', { instanceId: instance.id })
    await plugins.refresh()
  } catch (e) { error.value = (e as Error).message }
  finally { busy.value = false }
}

async function uninstallPlugin(plugin: PluginDescriptor): Promise<void> {
  try {
    await ElMessageBox.confirm(
      t('extCenter.uninstallConfirm', { name: plugin.name, count: instanceCount(plugin.id) }),
      t('extCenter.uninstallTitle'), { type: 'warning', confirmButtonText: t('extCenter.uninstallBtn'), cancelButtonText: t('extCenter.cancel') }
    )
  } catch { return }
  busy.value = true
  error.value = ''
  try {
    await pluginRequest('remove', { pluginId: plugin.id })
    await plugins.refresh()
    if (selected.value === 'plugin:' + plugin.id) selected.value = ''
  } catch (e) { error.value = (e as Error).message }
  finally { busy.value = false }
}

async function installRemote(source: PluginSource, entry: PluginSourceEntry): Promise<void> {
  try {
    await ElMessageBox.confirm(
      t('extSources.installConfirm', { source: source.name, name: entry.name, version: entry.version, host: new URL(entry.url).host }),
      t('extSources.installConfirmTitle'), { type: 'warning', confirmButtonText: t('extSources.install'), cancelButtonText: t('extCenter.cancel') }
    )
  } catch { return }
  busy.value = true
  error.value = ''
  try {
    await pluginRequest('sources:install', { sourceId: source.id, pluginId: entry.id, sha256: entry.sha256 })
    await plugins.refresh()
    selected.value = 'plugin:' + entry.id
  } catch (e) { error.value = (e as Error).message }
  finally { busy.value = false }
}

async function install(): Promise<void> {
  try {
    await ElMessageBox.confirm(t('extCenter.installFileConfirm'),
      t('extCenter.installFileTitle'), { type: 'warning', confirmButtonText: t('extCenter.chooseFile'), cancelButtonText: t('extCenter.cancel') })
  } catch { return }
  busy.value = true
  error.value = ''
  try {
    const { plugin } = await pluginRequest<{ plugin: PluginDescriptor }>('install:file')
    await plugins.refresh()
    kind.value = 'all'
    selected.value = 'plugin:' + plugin.id
  } catch (e) { if ((e as Error).name !== 'CANCELLED') error.value = (e as Error).message }
  finally { busy.value = false }
}
</script>

<template>
  <section class="extension-center converter-page panel">
    <header class="converter-head">
      <div><h1>{{ t('extCenter.title') }}</h1><p>{{ t('extCenter.subtitle') }}</p></div>
      <div class="converter-row">
        <el-button size="small" :icon="Refresh" :loading="refreshingSources" @click="refreshOnlineSources">{{ t('extSources.refresh') }}</el-button>
        <el-button size="small" :icon="Coin" @click="sourcesOpen = true">{{ t('extCenter.manageSources') }}</el-button>
        <el-button size="small" type="primary" :icon="Download" :loading="busy" @click="install">{{ t('extCenter.installFromFile') }}</el-button>
      </div>
    </header>
    <el-alert v-if="error || plugins.error" :title="error || plugins.error" type="error" :closable="false" role="alert" />
    <div class="extension-layout">
      <aside class="panel-section">
        <el-input
          v-model="query"
          size="small"
          clearable
          :prefix-icon="Search"
          :placeholder="t('extCenter.searchPlaceholder')"
          class="extension-search"
        />
        <el-radio-group v-model="kind" size="small" :aria-label="t('extCenter.typeAria')">
          <el-radio-button value="all">{{ t('extCenter.allCount', { count: total }) }}</el-radio-button>
          <el-radio-button value="plugin">{{ t('extCenter.devicePlugins') }}</el-radio-button>
          <el-radio-button value="builtin">{{ t('extCenter.builtinModules') }}</el-radio-button>
        </el-radio-group>
        <div class="extension-list">
          <button v-for="item in visibleTools" :key="item.key" type="button" :aria-pressed="item.key === detail?.key" @click="selected = item.key">
            <el-icon class="extension-icon"><component :is="item.icon" /></el-icon>
            <span>
              <strong>{{ item.name }}</strong>
              <small v-if="item.plugin">{{ t('extCenter.pluginSummary', { count: instanceCount(item.plugin.id) }) }}</small>
              <small v-else-if="item.remote">{{ item.remote.source.official ? t('extCenter.officialInstallable') : item.remote.source.name }} · v{{ item.remote.entry.version }}</small>
              <small v-else>{{ t('extCenter.builtinSummary') }}</small>
            </span>
          </button>
        </div>
      </aside>
      <article class="panel-section">
        <template v-if="detail">
          <div class="extension-summary">
            <el-icon class="extension-icon"><component :is="detail.icon" /></el-icon>
            <div>
              <h2>{{ detail.name }}</h2>
              <div class="extension-facts">
                <el-tag v-if="detail.plugin" size="small" type="info">v{{ detail.plugin.version }}</el-tag>
                <el-tag v-else-if="detail.remote" size="small" type="info">v{{ detail.remote.entry.version }}</el-tag>
                <el-tag v-if="detail.remote" size="small" type="primary" effect="plain">{{ detail.remote.source.name }}</el-tag>
                <el-tag v-else size="small" type="info">{{ t('extCenter.sourceLabel', { name: detail.plugin?.installSource?.name ?? (detail.tool || detail.plugin?.builtin ? t('extCenter.officialBuiltin') : t('extCenter.unrecorded')) }) }}</el-tag>
              </div>
            </div>
          </div>
          <p v-if="detail.tool || detail.plugin">{{ detail.tool?.description || detail.plugin?.description }}</p>
          <div v-if="detail.remote" class="module-entry">
            <div>
              <strong>{{ detail.remote.entry.id }}</strong>
              <p>{{ t('extCenter.supportedTransports', { transports: (detail.remote.entry.transports ?? []).join(', ') || 'serial' }) }}</p>
            </div>
            <el-button
              type="primary"
              size="small"
              :icon="Download"
              :loading="busy"
              :disabled="busy || detail.remote.entry.yanked || !isCompatible(detail.remote.entry)"
              @click="installRemote(detail.remote.source, detail.remote.entry)"
            >
              {{ t('extSources.install') }}
            </el-button>
          </div>
          <div v-if="detail.tool" class="module-entry">
            <div><strong>{{ t('extCenter.builtinModuleTitle') }}</strong><p>{{ t('extCenter.builtinModuleDesc') }}</p></div>
            <el-button type="primary" size="small" :icon="TopRight" @click="tabs.openTool(detail.tool)">{{ t('extCenter.openToolTab') }}</el-button>
          </div>
          <template v-if="detail.plugin">
            <div class="module-entry">
              <strong>{{ t('extCenter.instancesTitle') }}</strong>
              <el-button size="small" @click="edit(detail.plugin)">{{ t('extCenter.newInstance') }}</el-button>
            </div>
            <div v-for="instance in instances" :key="instance.id" class="module-entry instance-row">
              <div><strong>{{ instance.label }}</strong><p>{{ instanceState(instance) }}</p></div>
              <div>
                <el-button size="small" @click="edit(detail.plugin, instance)">{{ t('extCenter.editInstance') }}</el-button>
                <el-button v-if="binding(instance)" size="small" :icon="TopRight" @click="tabs.activate(binding(instance)!.id)">{{ t('extCenter.goToSession') }}</el-button>
                <el-button size="small" type="danger" plain @click="removeInstance(detail.plugin, instance)">{{ t('extCenter.delete') }}</el-button>
              </div>
            </div>
            <h3>{{ t('extCenter.capabilitiesTitle') }}</h3>
            <div class="converter-row"><el-tag v-for="capability in detail.plugin.capabilities" :key="capability" size="small">{{ capability }}</el-tag></div>
            <p>{{ t('extCenter.bindHint') }}</p>
            <div class="converter-row">
              <el-button v-if="!detail.plugin.builtin" size="small" type="danger" plain :loading="busy" @click="uninstallPlugin(detail.plugin)">{{ t('extCenter.uninstallPlugin') }}</el-button>
            </div>
            <details v-if="!detail.plugin.builtin" class="extension-install-note">
              <summary>{{ t('extCenter.isolationSummary') }}</summary>
              <p>{{ t('extCenter.isolationDesc') }}</p>
            </details>
          </template>
        </template>
        <el-empty v-else :description="t('extCenter.emptyPlugins')" :image-size="64" />
      </article>
    </div>
    <ExtensionSources v-model="sourcesOpen" />
    <DevicePluginEditor v-if="editingPlugin" v-model="editorOpen" :plugin="editingPlugin" :instance="editing" />
  </section>
</template>

<style scoped>
.extension-layout { display:grid; grid-template-columns:minmax(220px, 1fr) minmax(0, 2.25fr); gap:24px; align-items:start; }
.extension-layout > .panel-section { padding:0; border:0; border-radius:0; background:transparent; }
.extension-layout > article.panel-section { padding-inline-start:24px; border-inline-start:1px solid var(--el-border-color); }
.extension-search { margin-bottom:10px; }
.extension-summary { display:flex; align-items:center; gap:12px; }
.extension-facts { display:flex; flex-wrap:wrap; gap:6px; margin-top:6px; }
.extension-icon { width:36px; height:36px; flex:none; border-radius:8px; color:var(--el-color-primary); background:var(--el-color-primary-light-9); }
.extension-install-note { margin-top:16px; font-size:12px; }
.extension-install-note summary { cursor:pointer; }
.extension-list { display:grid; gap:4px; margin-block-start:12px; }
.extension-list button { display:flex; align-items:center; gap:10px; padding:10px 12px; border:1px solid var(--el-border-color-lighter); border-radius:8px; background:var(--el-bg-color-page); text-align:start; color:inherit; cursor:pointer; }
.extension-list button:hover { background:var(--el-fill-color-light); }
.extension-list button[aria-pressed="true"] { background:var(--el-color-primary-light-9); color:var(--el-color-primary); }
.extension-list button > span { display:grid; gap:4px; }
.extension-list strong { font-size:13px; }
.extension-list small, article p { font-size:12px; color:var(--el-text-color-secondary); }
.extension-center h2 { display:flex; align-items:center; gap:8px; margin:0; font-size:16px; font-weight:600; }
.module-entry { display:flex; align-items:center; justify-content:space-between; flex-wrap:wrap; gap:8px; padding:12px; border:1px solid var(--el-border-color-lighter); border-radius:8px; background:var(--el-bg-color-page); }
@container (max-width:560px) {
  .extension-layout { grid-template-columns:minmax(0,1fr); }
  .extension-layout > article.panel-section { padding-inline-start:0; border-inline-start:0; }
}
.instance-row { margin-block:8px; }
.instance-row p { margin:3px 0 0; }
</style>
