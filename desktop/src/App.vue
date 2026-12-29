<script setup lang="ts">
import type { Component } from 'vue'
import { onMounted } from 'vue'
import { useRoute } from 'vue-router'
import { Gauge, Settings } from '@lucide/vue'

import ToastHost from '@/components/common/ToastHost.vue'
import TitleBar from '@/components/common/TitleBar.vue'
import { ScrollArea } from '@/components/ui/scroll-area'
import { checkForUpdate, updateAvailable } from '@/composables/useUpdater'
import { isConfigured, refreshAppConfigured } from '@/composables/useAppConfig'
import { isTauri } from '@/lib/config'

const route = useRoute()

// 导航数据化：badge 按路由挂载，禁止按 label 文案匹配
interface NavItem {
  to: string
  label: string
  icon: Component
  badge?: 'update'
}

const nav: NavItem[] = [
  { to: '/', label: '仪表盘', icon: Gauge },
  { to: '/settings', label: '设置', icon: Settings, badge: 'update' },
]

// 当前项判定：总览精确匹配，其余前缀匹配（供强调样式用，与 active-class 解耦）
function isActive(to: string): boolean {
  return to === '/' ? route.path === '/' : route.path.startsWith(to)
}

// M5 拓展：启动即检查更新（Tauri 环境；红点挂设置页签）
void checkForUpdate()
void refreshAppConfigured()

onMounted(async () => {
  // 托盘隐藏气球已由 Rust 侧直接 show_balloon，前端仅可选监听 window-hidden-to-tray
  if (isTauri()) {
    try {
      const { listen } = await import('@tauri-apps/api/event')
      await listen('window-hidden-to-tray', () => {
        // 空实现：避免重复气球
      })
    } catch {}
  }
})
</script>

<template>
  <div class="flex flex-col h-screen overflow-hidden">
    <!-- 桌面端原生窗口毛玻璃自定义标题栏 -->
    <TitleBar />
    <div class="flex flex-1 min-h-0">
      <nav v-if="isConfigured" class="w-52 shrink-0 bg-card p-3">
        <div class="mb-5 px-2.5">
          <p class="text-sm font-semibold tracking-tight">Pony Proxy</p>
          <p class="mt-0.5 text-xs text-muted-foreground">个人代理网关</p>
        </div>
        <RouterLink
          v-for="item in nav"
          :key="item.to"
          :to="item.to"
          class="mb-0.5 flex items-center gap-2.5 rounded-lg px-2.5 py-1.5 text-sm transition-colors duration-150"
          :class="
            isActive(item.to)
              ? 'bg-accent font-medium text-foreground'
              : 'text-muted-foreground hover:bg-muted/60 hover:text-foreground'
          "
        >
          <component :is="item.icon" class="size-4 shrink-0" />
          <span class="truncate">{{ item.label }}</span>
          <span
            v-if="item.badge === 'update' && updateAvailable"
            class="ml-auto size-2 shrink-0 rounded-full bg-red-500"
            title="有新版本"
          />
        </RouterLink>
      </nav>
      <main class="flex-1 min-h-0 overflow-hidden">
        <ScrollArea class="h-full w-full">
          <div
            :class="
              isConfigured
                ? 'mx-auto max-w-4xl px-6 py-4 lg:px-8 lg:py-5'
                : 'w-full min-h-[calc(100vh-2.25rem)] flex flex-col justify-center'
            "
          >
            <RouterView />
          </div>
        </ScrollArea>
      </main>
    </div>
  </div>
  <!-- 全局 toast 层：仅挂载一次 -->
  <ToastHost />
</template>
