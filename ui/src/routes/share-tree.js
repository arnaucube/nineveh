// Restore the hierarchy from Nineveh's virtual paths and the configured share roots.
export function shareTree(roots, files) {
  const tree = new Map(roots.map((name, index) => {
    const path = `@@Nineveh-${index + 1}`;
    return [path, { path, name, folders: new Map(), files: [] }];
  }));

  for (const file of files) {
    const [root, ...relative] = file.remote.split('\\');
    let folder = tree.get(root);
    if (!folder || !relative.length) continue;

    for (const name of relative.slice(0, -1)) {
      if (!folder.folders.has(name)) {
        folder.folders.set(name, { path: `${folder.path}\\${name}`, name, folders: new Map(), files: [] });
      }
      folder = folder.folders.get(name);
    }
    folder.files.push(file);
  }

  return [...tree.values()];
}
