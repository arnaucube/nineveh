<script>
  import { onMount, tick } from 'svelte';
  import { listSearches, readSearchResults, saveSearch } from './search-history.js';
  import { shareTree } from './share-tree.js';
  import './nineveh.css';

  const sections = ['Search', 'Shares', 'Transfers', 'Connection'];
  const formats = ['PDF', 'DjVu', 'EPUB', 'MOBI', 'TXT', 'MD', 'TeX'];
  let section = $state('Search');
  let theme = $state('light');
  let status = $state(null);
  let account = $state('');
  let shares = $state([]);
  let transfers = $state([]);
  let savedDownloads = $state([]);
  let savedUploads = $state([]);
  let pastSearches = $state([]);
  let activeSearch = $state(null);
  let historyWarning = $state('');
  let results = $state(null);
  let resultSummary = $state(null);
  let legacyResults = $state(null);
  let query = $state('');
  let peer = $state('');
  let format = $state('');
  let username = $state('');
  let password = $state('');
  let working = $state('');
  let loading = $state('Loading Nineveh…');
  let loadId = 0;
  let refreshId = 0;
  let error = $state('');
  let notice = $state('');
  let filter = $state('');
  let expandedShares = $state({});

  let connection = $derived(status?.connected ? 'Online' : status || error ? 'Offline' : 'Checking connection');
  let visibleResults = $derived(results?.hits || []);
  let downloadedBySource = $derived(new Map([...savedDownloads].reverse().map(receipt => [sourceKey(receipt.source), receipt.saved])));
  let transferRows = $derived.by(() => {
    const currentDownloads = new Set(transfers.filter(transfer => transfer.direction === 'Download' && transfer.state === 'Complete').map(transfer => transfer.detail));
    const currentUploads = new Set(transfers.map(transfer => transfer.upload_receipt));
    const previousDownloads = savedDownloads.filter(receipt => !currentDownloads.has(receipt.saved)).map(receipt => ({
      id: `saved:${receipt.saved}`, saved: receipt.saved, name: receipt.saved,
      direction: 'Download', peer: receipt.source.peer, size: receipt.source.size, bytes: receipt.source.size, state: 'Complete',
    }));
    const previousUploads = savedUploads.filter(receipt => !currentUploads.has(receipt.id)).map(receipt => ({
      ...receipt, id: `upload:${receipt.id}`, historical: true, direction: 'Upload', bytes: receipt.size, state: 'Complete',
    }));
    return [...transfers, ...previousUploads, ...previousDownloads];
  });
  let shareFilter = $derived(filter.trim().toLowerCase());
  let visibleShares = $derived(shares.filter(file => file.remote.toLowerCase().includes(shareFilter)));
  let sharedFolders = $derived(shareTree(status?.shared_folders || [], visibleShares));

  // Keep requests on the local server's origin and surface readable errors.
  async function api(path, body) {
    const response = await fetch(`/api/${path}`, body === undefined ? undefined : {
      method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
    });
    if (!response.ok) {
      const problem = await response.json().catch(() => null);
      throw new Error(problem?.error || `Request failed (${response.status}).`);
    }
    if (response.status === 200) return response.json();
  }

  // Poll the current list and connection state while the browser is open.
  async function refresh(target = section) {
    const id = ++refreshId;
    try {
      const current = await api('status');
      if (id !== refreshId) return;
      status = current;
      if (status.connected && status.username) account = status.username;
    } catch (reason) {
      if (status && id === refreshId) status = { ...status, connected: false };
      throw reason;
    }
    if (target === 'Shares') {
      const current = await api('shares');
      if (id === refreshId) shares = current;
    }
    if (target === 'Transfers') {
      const [current, saved, uploads] = await Promise.all([api('transfers'), api('downloads'), api('uploads')]);
      if (id === refreshId) {
        transfers = current;
        savedDownloads = saved;
        savedUploads = uploads;
      }
    } else if (target === 'Search' && results?.total) {
      const saved = await api('downloads');
      if (id === refreshId) savedDownloads = saved;
    }
  }

  // Fit the account name on one line after either the text or its available width changes.
  function fitUsername(node) {
    const fit = () => {
      node.style.fontSize = '';
      if (node.clientWidth && node.scrollWidth > node.clientWidth) {
        const size = parseFloat(getComputedStyle(node).fontSize);
        node.style.fontSize = `${size * (node.clientWidth - 1) / node.scrollWidth}px`;
      }
    };
    const observer = new ResizeObserver(fit);
    observer.observe(node);
    return {
      update: () => { tick().then(fit); },
      destroy: () => observer.disconnect(),
    };
  }

  // Keep the theme active for the whole page and remember it when storage is available.
  function toggleTheme() {
    theme = theme === 'dark' ? 'light' : 'dark';
    document.documentElement.dataset.theme = theme;
    try {
      localStorage.setItem('nineveh-theme', theme);
    } catch {
      // The toggle still works when browser storage is blocked.
    }
  }

  onMount(() => {
    try {
      if (localStorage.getItem('nineveh-theme') === 'dark') theme = 'dark';
    } catch {
      // Use the default theme when browser storage is blocked.
    }
    document.documentElement.dataset.theme = theme;
    loadSection(section, 'Loading Nineveh…');
    listSearches().then(entries => {
      const combined = new Map([...entries, ...pastSearches].map(entry => [entry.id, entry]));
      pastSearches = [...combined.values()].sort((left, right) => right.startedAt - left.startedAt);
    }).catch(() => { historyWarning = 'This browser could not load search history.'; });
    const timer = setInterval(() => {
      if (!working && !loading) refresh().catch(() => {});
    }, 2500);
    return () => clearInterval(timer);
  });

  // Only the latest navigation can clear its spinner or surface a loading error.
  async function loadSection(target, label) {
    const id = ++loadId;
    loading = label;
    try { await refresh(target); }
    catch (reason) { if (id === loadId) error = reason.message; }
    finally { if (id === loadId) loading = ''; }
  }

  async function act(label, operation) {
    if (working) return;
    working = label;
    error = '';
    notice = '';
    try { await operation(); }
    catch (reason) { error = reason.message; }
    finally { working = ''; }
  }

  function navigate(target) {
    section = target;
    error = '';
    notice = '';
    loadSection(target, `Loading ${target.toLowerCase()}…`);
  }

  async function connect(event) {
    event.preventDefault();
    await act('Connecting…', async () => {
      try { await api('connect', { username, password }); }
      finally { password = ''; }
      await refresh();
      section = 'Search';
    });
  }

  async function lookup(event) {
    event?.preventDefault();
    const browse = event === undefined;
    await act(browse ? 'Reading shared folders…' : 'Searching Soulseek…', async () => {
      results = null;
      legacyResults = null;
      activeSearch = null;
      const entry = {
        id: crypto.getRandomValues(new Uint32Array(4)).join('-'), browse, query: browse ? '' : query.trim(), peer: peer.trim(), format,
        startedAt: Date.now(), count: 0, error: '',
      };
      try {
        const found = await api(browse ? 'browse' : 'search', { peer, query, format });
        results = found;
        entry.snapshot = found.id;
        entry.count = found.total;
        savedDownloads = await api('downloads').catch(() => savedDownloads);
      } catch (reason) {
        entry.error = reason.message;
        throw reason;
      } finally {
        activeSearch = entry.id;
        pastSearches = [entry, ...pastSearches];
        try { await saveSearch(entry); }
        catch {
          historyWarning = 'Some searches are available only in this tab.';
        }
      }
    });
  }

  // Restore the results and filter as they were when the search ran.
  function restoreSearch(entry) {
    return act('Loading search results…', async () => {
      let legacy = null;
      let restored = null;
      if (!entry.error) {
        if (entry.snapshot) {
          restored = await requestPage(entry.snapshot, 1, entry.format);
        } else {
          legacy = await readSearchResults(entry.id);
          if (!legacy) throw new Error('The saved search results could not be found.');
          restored = legacyPage(legacy, 1, entry.format);
        }
      }
      query = entry.query;
      peer = entry.peer;
      format = entry.format;
      activeSearch = entry.id;
      legacyResults = legacy;
      results = restored;
      error = entry.error;
      savedDownloads = await api('downloads').catch(() => savedDownloads);
    });
  }

  function requestPage(id, page, selectedFormat) {
    const params = new URLSearchParams({ page, format: selectedFormat });
    return api(`results/${encodeURIComponent(id)}?${params}`);
  }

  // Searches saved before server pagination already have a snapshot in the browser.
  function legacyPage(files, page, selectedFormat) {
    const matching = files.filter(file => !selectedFormat ||
      (selectedFormat === 'DjVu' ? ['djvu', 'djv'].includes(file.format) : file.format === selectedFormat.toLowerCase()));
    const start = (page - 1) * 25;
    return { hits: matching.slice(start, start + 25), total: files.length, matching: matching.length, page, pages: Math.max(1, Math.ceil(matching.length / 25)) };
  }

  function changePage(page, selectedFormat = format) {
    if (!results) {
      format = selectedFormat;
      return;
    }
    return act('Loading search results…', async () => {
      const paging = format === selectedFormat;
      results = legacyResults ? legacyPage(legacyResults, page, selectedFormat) : await requestPage(results.id, page, selectedFormat);
      format = selectedFormat;
      if (paging) {
        await tick();
        resultSummary?.focus();
      }
    });
  }

  function download(file) {
    return act('Requesting download…', async () => {
      await api('downloads', { peer: file.peer, filename: file.filename, size: file.size });
      notice = `${file.name} queued. See Transfers for progress.`;
    });
  }

  // A Soulseek file is identified by its uploader and wire filename, not by its basename alone.
  function sourceKey(file) {
    return JSON.stringify([file.peer, file.filename, file.size]);
  }

  function savedUrl(name) {
    return `/documents?saved=${encodeURIComponent(name)}`;
  }

  function transferUrl(transfer) {
    if (transfer.saved) return savedUrl(transfer.saved);
    if (transfer.historical && transfer.shared) return `/documents?share=${encodeURIComponent(transfer.shared)}`;
    return `/documents?transfer=${transfer.id}`;
  }

  function dateTime(timestamp) {
    return new Date(timestamp).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
  }

  function size(bytes) {
    const unit = bytes < 1024 ? 0 : Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), 3);
    return `${(bytes / 1024 ** unit).toFixed(unit ? 1 : 0)} ${['B', 'KiB', 'MiB', 'GiB'][unit]}`;
  }

  // Show the remote folder separately from the filename in the file list.
  function folderOf(path) {
    return path.slice(0, Math.max(0, path.lastIndexOf('\\'), path.lastIndexOf('/')));
  }
</script>

<svelte:head>
  <title>Nineveh · {section}</title>
  <meta name="description" content="Share and find documents on Soulseek." />
</svelte:head>

{#snippet signIn()}
  <form class="signin" onsubmit={connect}>
    {#if status?.startup_error}<p class="error" role="alert">{status.startup_error}</p>{/if}
    <label>Soulseek username <input required maxlength="128" autocomplete="username" bind:value={username} /></label>
    <label>Password <input required type="password" autocomplete="current-password" bind:value={password} /></label>
    <div><button class="primary" disabled={!!working}>Connect</button></div>
  </form>
{/snippet}

{#snippet sharedFolder(folder, root = false)}
  <li class:share-root={root}>
    <details open={!!shareFilter || (expandedShares[folder.path] ?? root)} ontoggle={event => {
      if (!shareFilter) expandedShares[folder.path] = event.currentTarget.open;
    }}>
      <summary>{folder.name}</summary>
      {#if folder.folders.size || folder.files.length}
        <ul class="share-children">
          {#each folder.folders.values() as child (child.path)}
            {@render sharedFolder(child)}
          {/each}
          {#each folder.files as file (file.remote)}
            <li class="share-file">
              <a class="document-link" href={`/documents?share=${encodeURIComponent(file.remote)}`} target="_blank" rel="noopener">{file.name}</a>
              <span class="secondary share-size">{size(file.size)}</span>
            </li>
          {/each}
        </ul>
      {:else}
        <p class="secondary share-empty">No shared documents in this folder.</p>
      {/if}
    </details>
  </li>
{/snippet}

<div class="layout">
  <header class="topbar">
    <div class="topbar-inner">
      <a class="brand" href="/">Nineveh</a>
      <nav aria-label="Nineveh">
        {#each sections as item}
          <button type="button" class:active={section === item} aria-current={section === item ? 'page' : undefined} onclick={() => navigate(item)}>{item}</button>
        {/each}
      </nav>
      <div class="session" title={account ? `${account} · ${connection}` : connection} aria-live="polite">
        <span class="connection-dot" class:online={connection === 'Online'} class:offline={connection === 'Offline'} aria-hidden="true"></span>
        {#if account}<span class="visually-hidden">{connection}: </span>{/if}
        <span class="session-name" use:fitUsername={account || connection}>{account || connection}</span>
      </div>
      <button class="theme-toggle" type="button" aria-pressed={theme === 'dark'} aria-label="Dark theme" title={theme === 'dark' ? 'Switch to light theme' : 'Switch to dark theme'} onclick={toggleTheme}>
        <span aria-hidden="true">{theme === 'dark' ? '☀︎' : '☾'}</span>
      </button>
    </div>
  </header>

  <main>
    <header class="heading">
      <h1>{section === 'Search' ? 'Find documents' : section === 'Shares' ? 'Shared documents' : section === 'Connection' ? 'Soulseek connection' : section}</h1>
      {#if section === 'Shares'}
        <button type="button" disabled={!!working} onclick={() => act('Scanning…', async () => { await api('shares/rescan', {}); await refresh(); notice = 'Document list updated.'; })}>Rescan folders</button>
      {/if}
    </header>

    {#if error}<p class="error feedback" role="alert">{error}</p>{/if}
    {#if working || loading}
      <p class="feedback pending" role="status"><span class="spinner" aria-hidden="true"></span>{working || loading}</p>
    {:else if notice}
      <p class="feedback" role="status">{notice}</p>
    {/if}

    {#if section === 'Search'}
      {#if status?.connected}
        <form class="search" onsubmit={lookup}>
          <label for="query">Filename or keywords</label>
          <div class="query">
            <input id="query" type="search" required maxlength="240" bind:value={query} />
            <button class="primary" disabled={!!working}><span class="search-icon" aria-hidden="true"></span>Search</button>
          </div>
          <div class="filters">
            <label>Friend’s username <input placeholder="Optional" maxlength="128" bind:value={peer} /></label>
            <label>Format <select aria-label="Format" value={format} disabled={!!working} onchange={event => {
              const next = event.currentTarget.value;
              event.currentTarget.value = format;
              changePage(1, next);
            }}><option value="">All documents</option>{#each formats as option}<option>{option}</option>{/each}</select></label>
            <button type="button" class="browse" disabled={!!working || !peer.trim()} onclick={() => lookup()}>Browse friend</button>
          </div>
        </form>
      {:else if status}
        <p class="intro">Connect to Soulseek to search for documents.</p>
        {@render signIn()}
      {/if}
      {#if visibleResults.length}
        <p class="count" role="status" tabindex="-1" bind:this={resultSummary}>{results.matching} {results.matching === 1 ? 'document' : 'documents'}</p>
        <table aria-label="Search results" class="files">
          <thead><tr><th scope="col">Filename</th><th scope="col" class="wide-only">User</th><th scope="col" class="wide-only">Type</th><th scope="col" class="number wide-only">Size</th><th scope="col"><span class="visually-hidden">Action</span></th></tr></thead>
          <tbody>
            {#each visibleResults as file (sourceKey(file))}
              {@const saved = downloadedBySource.get(sourceKey(file))}
              <tr>
                <td class="filename">
                  {#if saved}
                    <a class="document-link" href={savedUrl(saved)} target="_blank" rel="noopener">{file.name}</a>
                    <span class="downloaded-label">Downloaded</span>
                  {:else}
                    <strong>{file.name}</strong>
                  {/if}
                  {#if folderOf(file.path)}<span class="secondary">{folderOf(file.path)}</span>{/if}
                  <span class="secondary narrow-only">{file.peer} · {file.format.toUpperCase()} · {size(file.size)}</span>
                </td>
                <td class="wide-only">{file.peer}</td>
                <td class="wide-only">{file.format.toUpperCase()}</td>
                <td class="number wide-only">{size(file.size)}</td>
                <td class="row-action"><button type="button" disabled={!!working || !status?.connected} onclick={() => download(file)}>{saved ? 'Download again' : 'Download'}</button></td>
              </tr>
            {/each}
          </tbody>
        </table>
        {#if results.pages > 1}
          <div class="pagination" role="group" aria-label="Result pages">
            <button type="button" disabled={!!working || results.page === 1} onclick={() => changePage(results.page - 1)}>Previous</button>
            <span role="status">Page {results.page} of {results.pages}</span>
            <button type="button" disabled={!!working || results.page === results.pages} onclick={() => changePage(results.page + 1)}>Next</button>
          </div>
        {/if}
      {:else if results}
        <p class="count" role="status">No matching documents.</p>
      {/if}
      <section class="search-history" aria-labelledby="search-history-title">
        <h2 id="search-history-title">Search history</h2>
        {#if historyWarning}<p class="secondary">{historyWarning}</p>{/if}
        {#if pastSearches.length}
          <div class="history-list">
            <table aria-label="Search history" class="files">
              <thead><tr><th scope="col">Activity</th><th scope="col">Scope</th><th scope="col" class="number">Results</th><th scope="col" class="wide-only">When</th></tr></thead>
              <tbody>
                {#each pastSearches as entry (entry.id)}
                  <tr class:active-search={entry.id === activeSearch}>
                    <td class="filename">
                      <button type="button" class="history-query" disabled={!!working} aria-current={entry.id === activeSearch ? 'true' : undefined} onclick={() => restoreSearch(entry)}>{entry.browse ? 'Browse friend' : entry.query}</button>
                      <span class="secondary narrow-only">{dateTime(entry.startedAt)}</span>
                    </td>
                    <td>{entry.peer || 'Network'}</td>
                    <td class="number">{entry.error ? 'Failed' : entry.count}</td>
                    <td class="wide-only">{dateTime(entry.startedAt)}</td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        {:else}
          <p class="secondary">No saved searches yet.</p>
        {/if}
      </section>
    {:else if section === 'Shares' && !loading}
      {#if status?.shared_folders.length}
        <p class="intro">These documents are available to Soulseek users while you’re connected.</p>
        <label class="share-filter">Filter shared documents <input type="search" bind:value={filter} /></label>
        <p class="count">{visibleShares.length} {visibleShares.length === 1 ? 'document' : 'documents'}</p>
        {#if shareFilter && !visibleShares.length}
          <p class="count">No matching documents.</p>
        {:else}
          <ul class="share-tree" aria-label="Shared folders">
            {#each sharedFolders as folder (folder.path)}
              {#if !shareFilter || folder.folders.size || folder.files.length}
                {@render sharedFolder(folder, true)}
              {/if}
            {/each}
          </ul>
        {/if}
      {:else}
        <p class="intro">Start Nineveh with <code>--share /path/to/documents</code> to share a folder.</p>
      {/if}
    {:else if section === 'Transfers' && !loading}
      {#if status}<p class="intro">Downloads are saved to <code>{status.download_folder}</code>.</p>{/if}
      {#if transferRows.length}
        <table aria-label="File transfers" class="files transfers">
          <thead><tr><th scope="col">Filename</th><th scope="col" class="wide-only">Direction</th><th scope="col" class="wide-only">User</th><th scope="col">Progress</th><th scope="col">Status</th></tr></thead>
          <tbody>
            {#each transferRows as transfer (transfer.id)}
              <tr>
                <td class="filename">
                  {#if transfer.shared || (transfer.direction === 'Download' && transfer.state === 'Complete')}
                    <a class="document-link" href={transferUrl(transfer)} target="_blank" rel="noopener">{transfer.name}</a>
                  {:else}
                    <strong>{transfer.name}</strong>
                  {/if}
                  <span class="secondary narrow-only">{transfer.direction} · {transfer.peer}</span>
                  {#if transfer.detail}<span class="secondary">{transfer.detail}</span>{/if}
                </td>
                <td class="wide-only">{transfer.direction}</td>
                <td class="wide-only">{transfer.peer}</td>
                <td class="numbers">
                  {size(transfer.bytes)} of {size(transfer.size)}
                  {#if transfer.state === 'Transferring'}<progress max={transfer.size || 1} value={transfer.bytes} aria-label={`Progress for ${transfer.name}`}></progress>{/if}
                </td>
                <td>
                  <span>{transfer.state}</span>
                  {#if transfer.completed_at || transfer.started_at}
                    <time class="secondary transfer-time" datetime={new Date(transfer.completed_at || transfer.started_at).toISOString()}>{dateTime(transfer.completed_at || transfer.started_at)}</time>
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      {:else}
        <p class="count">No transfers yet.</p>
      {/if}
    {:else if section === 'Connection' && status?.connected}
      <p class="intro">Connected as <strong>{status.username}</strong>.</p>
      <button type="button" disabled={!!working} onclick={() => act('Disconnecting…', async () => { await api('disconnect', {}); results = null; await refresh(); })}>Disconnect</button>
    {:else if section === 'Connection' && status}
      {@render signIn()}
    {/if}
  </main>
</div>
