<script>
  import { onMount } from 'svelte';
  import './archive.css';

  const pages = ['Search', 'Downloads', 'Shares', 'Settings'];
  const metadataFields = ['doi', 'isbn', 'arxiv', 'edition', 'language', 'rights'];
  const metadataLabels = { doi: 'DOI', isbn: 'ISBN', arxiv: 'arXiv', edition: 'Edition', language: 'Language', rights: 'Rights' };
  let page = $state('Search');
  let query = $state({ q: '', format: '', year: '', identifier: '', identifierType: 'doi' });
  let results = $state(null);
  let currentQuery = $state(null);
  let downloads = $state([]);
  let shares = $state([]);
  let settings = $state(null);
  let editing = $state(null);
  let status = $state(null);
  let error = $state('');
  let message = $state('');
  let busy = $state(false);
  let theme = $state(null);
  let prefersDark = $state(false);
  let darkTheme = $derived(theme === 'dark' || (theme === null && prefersDark));
  let draft = $state({ indexes: '', share_dirs: '', extra_formats: '', download_dir: '', transfer_listen: '', transfer_advertise: '', allow_private_peers: false });
  let formats = $derived([...new Set(['pdf', 'djvu', 'epub', 'mobi', ...(settings?.extra_formats || [])])]);

  // Send all management requests to the Rust server on the page's origin.
  async function api(path, method = 'GET', body) {
    const response = await fetch('/api' + path, {
      method,
      ...(body === undefined ? {} : { headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) })
    });
    if (!response.ok) {
      const problem = await response.json().catch(() => ({}));
      throw new Error(problem.error || `Request failed (${response.status})`);
    }
    return response.status === 204 ? null : response.json().catch(() => null);
  }

  // Refresh only the visible activity list.
  async function refresh() {
    if (page === 'Downloads') downloads = await api('/downloads');
    if (page === 'Shares') shares = await api('/shares');
  }

  function showError(reason) { error = reason.message; }

  // Apply the chosen theme immediately and remember it when storage is available.
  function toggleTheme() {
    theme = darkTheme ? 'light' : 'dark';
    document.documentElement.dataset.theme = theme;
    try { localStorage.setItem('sageco-theme', theme); } catch { /* The current page still uses the choice. */ }
  }

  onMount(() => {
    const preference = window.matchMedia('(prefers-color-scheme: dark)');
    const updatePreference = () => { prefersDark = preference.matches; };
    theme = document.documentElement.dataset.theme || null;
    updatePreference();
    preference.addEventListener('change', updatePreference);

    Promise.all([api('/status'), api('/settings')]).then(([node, config]) => {
      status = node;
      loadSettings(config);
    }).catch(showError);
    const interval = setInterval(() => refresh().catch(showError), 2000);
    return () => {
      clearInterval(interval);
      preference.removeEventListener('change', updatePreference);
    };
  });

  async function perform(task) {
    error = '';
    message = '';
    busy = true;
    try { await task(); } catch (reason) { showError(reason); }
    finally { busy = false; }
  }

  function navigate(target) {
    page = target;
    error = '';
    message = '';
    refresh().catch(showError);
  }

  function queryParams() {
    const params = { q: query.q.trim() };
    if (query.format) params.format = query.format;
    if (query.year) params.year = Number(query.year);
    if (query.identifier.trim()) params[query.identifierType] = query.identifier.trim();
    return params;
  }

  // Merge further pages by file ID and publisher, preserving the selected source.
  async function search(more = false) {
    await perform(async () => {
      if (!more) currentQuery = queryParams();
      const next = await api('/search', 'POST', {
        query: currentQuery,
        ...(more ? { cursors: results.cursors } : {})
      });
      if (more) {
        const previous = new Map(results.groups.map(group => [group.file_id, group]));
        for (const group of next.groups) {
          const earlier = previous.get(group.file_id);
          if (earlier) {
            const sources = new Map(earlier.sources.map(source => [source.publisher, source]));
            for (const source of group.sources) sources.set(source.publisher, source);
            earlier.sources = [...sources.values()];
          } else previous.set(group.file_id, group);
        }
        next.groups = [...previous.values()];
        next.responded = [...new Set([...results.responded, ...next.responded])];
        next.unavailable = [...new Set([...results.unavailable, ...next.unavailable])];
      }
      results = next;
    });
  }

  async function queue(group, publisher) {
    await perform(async () => {
      const selected = group.sources.find(source => source.publisher === publisher) || group.sources[0];
      const sources = [selected, ...group.sources.filter(source => source !== selected)];
      await api('/downloads', 'POST', { sources });
      message = `Queued ${group.metadata.title}.`;
    });
  }

  function displaySize(bytes) {
    if (bytes < 1024) return `${bytes} B`;
    const unit = Math.min(3, Math.floor(Math.log(bytes) / Math.log(1024)));
    return `${(bytes / 1024 ** unit).toFixed(1)} ${['B', 'KiB', 'MiB', 'GiB'][unit]}`;
  }

  function percent(download) {
    return Math.min(100, Math.round(100 * download.received / (download.size || 1)));
  }

  function loadSettings(config) {
    settings = config;
    draft = {
      ...config,
      indexes: config.indexes.join('\n'),
      share_dirs: config.share_dirs.join('\n'),
      extra_formats: config.extra_formats.join(', '),
      transfer_listen: config.transfer_listen || '',
      transfer_advertise: config.transfer_advertise || ''
    };
  }

  const lines = value => value.split('\n').map(line => line.trim()).filter(Boolean);
  async function saveSettings() {
    await perform(async () => {
      const saved = await api('/settings', 'PUT', {
        ...draft,
        indexes: lines(draft.indexes),
        share_dirs: lines(draft.share_dirs),
        extra_formats: draft.extra_formats.split(/[,\s]+/).filter(Boolean),
        transfer_listen: draft.transfer_listen.trim() || null,
        transfer_advertise: draft.transfer_advertise.trim() || null
      });
      loadSettings(saved.settings);
      status = await api('/status');
      message = saved.restart_required ? 'Settings saved. Restart Sageco to change the listening address.' : 'Settings saved.';
    });
  }

  function edit(share) {
    editing = { file_id: share.file_id, ...share.metadata, authors: share.metadata.authors.join('\n') };
  }
  async function saveMetadata() {
    await perform(async () => {
      const { file_id, authors, year, ...fields } = editing;
      await api(`/shares/${file_id}/metadata`, 'PUT', {
        ...fields, authors: lines(authors), year: year || null
      });
      editing = null;
      await refresh();
    });
  }

  async function updateResource(path, success) {
    await perform(async () => {
      await api(path, 'POST');
      await refresh();
      message = success;
    });
  }
</script>

<svelte:head>
  <title>Sageco · {page}</title>
  <meta name="description" content="Manage your Sageco peer and document archive." />
</svelte:head>

<div class="shell">
  <header class="masthead">
    <div class="frame bar">
      <a class="wordmark" href="/">Sageco</a>
      <nav class="tabs" aria-label="Management">
        {#each pages as tab}
          <button type="button" class:current={page === tab} aria-current={page === tab ? 'page' : undefined} onclick={() => navigate(tab)}>{tab}</button>
        {/each}
      </nav>
      <div class="header-controls">
        {#if status}
          <span class="connection">{status.index_count} {status.index_count === 1 ? 'index' : 'indexes'} configured</span>
        {/if}
        <button type="button" class="theme-toggle" onclick={toggleTheme}>{darkTheme ? 'Light theme' : 'Dark theme'}</button>
      </div>
    </div>
  </header>

  <main class="frame">
    <div class="page-title">
      <h1>{page}</h1>
      {#if page === 'Shares'}
        <button class="primary" disabled={busy} onclick={() => updateResource('/shares/scan', 'Scan complete.')}>Scan folders</button>
      {/if}
    </div>

    {#if error}<p class="notice error" role="alert">{error}</p>{/if}
    {#if message}<p class="notice" role="status">{message}</p>{/if}

    {#if page === 'Search'}
      <form class="search-panel" onsubmit={event => { event.preventDefault(); search(); }}>
        <label for="search-query">Title or author</label>
        <div class="search-row">
          <input id="search-query" type="search" bind:value={query.q} />
          <button class="primary" disabled={busy}>Search</button>
        </div>
        <div class="filters">
          <label>Format
            <select bind:value={query.format}>
              <option value="">All allowed formats</option>
              {#each formats as format}<option value={format}>{format.toUpperCase()}</option>{/each}
            </select>
          </label>
          <label>Year <input type="number" min="1" max="65535" placeholder="Any year" bind:value={query.year} /></label>
          <fieldset>
            <legend>Identifier</legend>
            <div class="identifier">
              <select aria-label="Identifier type" bind:value={query.identifierType}>
                <option value="doi">DOI</option><option value="isbn">ISBN</option><option value="arxiv">arXiv</option>
              </select>
              <input aria-label="Identifier value" bind:value={query.identifier} />
            </div>
          </fieldset>
        </div>
      </form>
      {#if status && status.index_count === 0}
        <p class="empty">Add an index URL in <button class="link" onclick={() => navigate('Settings')}>Settings</button> to search for documents.</p>
      {:else if results}
        <p class="result-count" role="status">{results.groups.length} {results.groups.length === 1 ? 'result' : 'results'} · {results.responded.length} indexes responded{results.unavailable.length ? ` · ${results.unavailable.length} unavailable` : ''}</p>
        <div class="entries">
          {#each results.groups as group (group.file_id)}
            <article class="entry">
              <div>
                <h2>{group.metadata.title}</h2>
                <p class="muted">{[group.metadata.authors.join(', '), group.metadata.year].filter(Boolean).join(' · ')}</p>
                <p class="meta">{group.format.toUpperCase()} · {displaySize(group.size)} · {group.sources.length} {group.sources.length === 1 ? 'source' : 'sources'}</p>
              </div>
              <form class="actions" onsubmit={event => { event.preventDefault(); queue(group, new FormData(event.currentTarget).get('publisher')); }}>
                {#if group.sources.length > 1}
                  <select name="publisher" aria-label="Publisher">
                    {#each group.sources as source}
                      <option value={source.publisher}>Peer {source.publisher.slice(0, 10)}</option>
                    {/each}
                  </select>
                {/if}
                <button class="primary" disabled={busy}>Download</button>
              </form>
            </article>
          {/each}
        </div>
        {#if Object.keys(results.cursors).length}
          <button class="more" disabled={busy} onclick={() => search(true)}>Load more</button>
        {/if}
      {/if}
    {:else if page === 'Downloads'}
      {#if !downloads.length}<p class="empty">Your download queue is empty.</p>{/if}
      <div class="entries">
        {#each downloads as download (download.file_id)}
          <article class="entry">
            <div class="grow">
              <h2>{download.title}</h2>
              <p class="meta">{download.format.toUpperCase()} · {displaySize(download.received)} of {displaySize(download.size)} · {download.state}</p>
              <progress max="100" value={percent(download)} aria-label={'Progress for ' + download.title}></progress>
              {#if download.error}<p class="muted">{download.error}</p>{/if}
              {#if download.state === 'complete'}<p class="path">{download.destination}</p>{/if}
            </div>
            <div class="actions">
              {#if ['queued', 'running'].includes(download.state)}
                <button disabled={busy} onclick={() => updateResource(`/downloads/${download.file_id}/pause`, 'Download paused.')}>Pause</button>
              {:else if ['paused', 'failed'].includes(download.state)}
                <button disabled={busy} onclick={() => updateResource(`/downloads/${download.file_id}/resume`, 'Download queued.')}>Resume</button>
              {/if}
              {#if !['complete', 'cancelled'].includes(download.state)}
                <button disabled={busy} onclick={() => updateResource(`/downloads/${download.file_id}/cancel`, 'Download cancelled.')}>Cancel</button>
              {/if}
            </div>
          </article>
        {/each}
      </div>
    {:else if page === 'Shares'}
      {#if editing}
        <form class="settings editor" onsubmit={event => { event.preventDefault(); saveMetadata(); }}>
          <h2>Edit metadata</h2>
          <label>Title <input required bind:value={editing.title} /></label>
          <label>Authors <textarea rows="2" bind:value={editing.authors} placeholder="One author per line"></textarea></label>
          <label>Year <input type="number" min="1" max="65535" bind:value={editing.year} /></label>
          {#each metadataFields as field}
            <label>{metadataLabels[field]} <input bind:value={editing[field]} /></label>
          {/each}
          <div class="actions"><button class="primary" disabled={busy}>Save metadata</button><button type="button" onclick={() => editing = null}>Cancel</button></div>
        </form>
      {/if}
      {#if !shares.length}
        <p class="empty">Add folders in <button class="link" onclick={() => navigate('Settings')}>Settings</button>, then scan to find documents to share.</p>
      {/if}
      <div class="entries">
        {#each shares as share (share.file_id)}
          <article class="entry">
            <div>
              <h2>{share.metadata.title}</h2>
              <p class="path">{share.path}</p>
              <p class="meta">{share.format.toUpperCase()} · {displaySize(share.size)} · {share.published ? `${share.indexes.length}/${share.replica_target} indexes accepted` : 'Private'}</p>
              {#if share.indexes.length}<p class="path">{share.indexes.join(', ')}</p>{/if}
            </div>
            <div class="actions">
              <button onclick={() => edit(share)}>Edit metadata</button>
              {#if share.published}
                <button disabled={busy} onclick={() => updateResource(`/shares/${share.file_id}/withdraw`, 'Share withdrawn.')}>Withdraw</button>
              {:else}
                <button class="primary" disabled={busy} onclick={() => updateResource(`/shares/${share.file_id}/publish`, 'Publication queued.')}>Publish</button>
              {/if}
            </div>
          </article>
        {/each}
      </div>
    {:else if settings}
      <form class="settings" onsubmit={event => { event.preventDefault(); saveSettings(); }}>
        <label>Index URLs <textarea rows="3" bind:value={draft.indexes} placeholder="One URL per line"></textarea></label>
        <label>Share folders <textarea rows="3" bind:value={draft.share_dirs} placeholder="One folder path per line"></textarea></label>
        <label>Download folder <input required bind:value={draft.download_dir} /></label>
        <label>Additional formats <input placeholder="cbz, txt" bind:value={draft.extra_formats} /></label>
        <label>Peer listen address <input placeholder="0.0.0.0:57633" bind:value={draft.transfer_listen} /></label>
        <label>Advertised peer address <input placeholder="IP:port" bind:value={draft.transfer_advertise} /></label>
        <label class="checkbox"><input type="checkbox" bind:checked={draft.allow_private_peers} /> Allow private peer addresses</label>
        <div><button class="primary" disabled={busy}>Save settings</button></div>
      </form>
    {/if}
  </main>
</div>
