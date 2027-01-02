/** 下载百分比。大小未知时按 0 处理；全部下完才显示 100。 */
export function updatePercent(done: number, size: number): number {
  if (!(size > 0) || !(done > 0)) return 0;
  return Math.min(100, Math.floor((done / size) * 100));
}

export const formatPackageSize = (bytes: number): string => `${(bytes / 1024 / 1024).toFixed(1)} MB`;
