/** Portal mount point created by the app shell and by the test setup. */
export function getOverlayRoot(): HTMLElement {
  const root = document.getElementById('lagun-overlays')
  if (!root) throw new Error('Missing #lagun-overlays portal root')
  return root
}
