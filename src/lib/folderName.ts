/** The last segment of a path — how a folder or file is named in the app's
    lists; the full path lives in the hover hint. */
export function folderName(path: string): string {
  const parts = path.split("/").filter(Boolean);
  return parts[parts.length - 1] ?? path;
}
