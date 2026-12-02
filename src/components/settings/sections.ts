/**
 * 设置分类表：**标题栏「设置」菜单与面板左栏共用的唯一来源**。
 *
 * 为什么单独成文件而不是放在 SettingsModal.tsx 里：TitleBar 静态导入 SECTIONS 会
 * 把整个设置弹窗（六个分类 + 各自的依赖）拉进首屏 chunk，破坏 TitleBar 的按需加载
 * 拆分；而菜单又必须同步渲染分类列表。放在这个无依赖的小模块里，两边都只进常量。
 *
 * 顺序即显示顺序（左栏与菜单一致），增删分类只改这一处。
 *
 * `menu: true` = 同时出现在标题栏「设置」下拉（常用项）；其余分类只在面板左栏，
 * 下拉保持短小。它只是一处标记而不是第二份列表——菜单项仍从这里派生。
 */
export type SettingsSection = 'general' | 'editor' | 'node' | 'ai' | 'aiRules' | 'serviceBoot';

export const SECTIONS: { key: SettingsSection; label: string; menu?: boolean }[] = [
  { key: 'general', label: '通用', menu: true },
  { key: 'editor', label: '编辑器' },
  { key: 'node', label: 'Node 版本', menu: true },
  { key: 'ai', label: 'AI 运行时' },
  { key: 'aiRules', label: 'AI 规则', menu: true },
  { key: 'serviceBoot', label: '服务开机启动' },
];
