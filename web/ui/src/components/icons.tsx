/** 文件和目录的小图标：内联 SVG，不依赖系统有没有 emoji 字体。 */
const base = { width: 16, height: 16, viewBox: '0 0 16 16', style: { verticalAlign: '-3px', marginRight: 6 }, 'aria-hidden': true } as const

export const FolderIcon = () => (
  <svg {...base} fill="currentColor" opacity=".85">
    <path d="M1.5 3.5A1 1 0 0 1 2.5 2.5h3.2l1.3 1.5h6.5a1 1 0 0 1 1 1v7.5a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1z" />
  </svg>
)

export const FileIcon = () => (
  <svg {...base} fill="none" stroke="currentColor" strokeWidth="1.2" opacity=".6">
    <path d="M3.5 1.5h5.5l3.5 3.5v9a.5.5 0 0 1-.5.5h-8.5a.5.5 0 0 1-.5-.5v-12a.5.5 0 0 1 .5-.5zM9 1.5V5h3.5" />
  </svg>
)
