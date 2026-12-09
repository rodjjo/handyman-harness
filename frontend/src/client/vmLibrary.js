// The VM media library: images, recipes, architectures and machine types.
//
// Mixed into `HarnessClient.prototype` by `client.js`; the transport and the shared state
// helpers come from `./shared.js`.

export const vmLibraryMethods = {
  // `GET /api/vm-images?session_id=…[&kind=…]`. Loaded without a kind, the answer is the whole
  // library (the three sections the modal renders); with one, just that kind. Only the unfiltered
  // answer is remembered for the Tool box's badge, so a per-kind refresh cannot shrink it.
  async loadVmImages(sessionId, kind = '') {
    if (!sessionId) return null;
    const query = `session_id=${encodeURIComponent(sessionId)}${kind ? `&kind=${encodeURIComponent(kind)}` : ''}`;
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(`${this.baseUrl}/api/vm-images?${query}`, { credentials: 'same-origin' }),
      );
    } catch {
      body = null;
    }
    if (body && body.status === 'ok' && !kind) {
      this._vmImages.set(sessionId, body);
      this.notify();
    }
    return body;
  },

  // The library as last loaded (`{ status, images }`), or `null` before the first load.
  getVmImages(sessionId) {
    return this._vmImages.get(sessionId) ?? null;
  },

  // Adopt a file that already exists — in the workspace, or at an absolute host path when the
  // operator allowed host paths (`POST /api/vm-images`).
  async addVmImage(sessionId, spec = {}) {
    return this._vmPost('/api/vm-images', { session_id: sessionId, ...spec });
  },

  // The upload's URL. The body is the raw bytes (no multipart, no base64) and every descriptor
  // is a query parameter, exactly as the contract specifies.
  vmImageUploadUrl(sessionId, { kind, name, arch, machine, format, virtualSize, boot, code, vars } = {}) {
    const params = new URLSearchParams();
    params.set('session_id', sessionId ?? '');
    params.set('kind', kind ?? '');
    params.set('name', name ?? '');
    if (arch) params.set('arch', arch);
    if (machine) params.set('machine', machine);
    if (format) params.set('format', format);
    if (virtualSize) params.set('virtual_size', virtualSize);
    if (boot) params.set('boot', boot);
    if (code) params.set('code', code);
    if (vars) params.set('vars', vars);
    return `${this.baseUrl}/api/vm-images/upload?${params.toString()}`;
  },

  // Upload one file as the raw request body. `upload.onprogress` is the only reason this uses
  // XHR rather than `fetch`: the operator gets a determinate bar for a multi-gigabyte disk.
  uploadVmImage({ sessionId, file, kind, name, arch, machine, format, virtualSize, boot, code, vars, onProgress } = {}) {
    const XHR = this.XMLHttpRequestImpl;
    if (typeof XHR !== 'function') {
      return Promise.resolve({ status: 'error', error: 'this browser cannot upload a file' });
    }
    const url = this.vmImageUploadUrl(sessionId, { kind, name, arch, machine, format, virtualSize, boot, code, vars });
    return new Promise((resolve) => {
      const request = new XHR();
      request.open('POST', url);
      request.setRequestHeader?.('Content-Type', 'application/octet-stream');
      if (request.upload) {
        request.upload.onprogress = (event) => {
          if (event?.lengthComputable && event.total > 0) onProgress?.(event.loaded / event.total);
        };
      }
      request.onload = () => {
        let body = null;
        try {
          body = JSON.parse(request.responseText);
        } catch {
          body = null;
        }
        if (request.status >= 200 && request.status < 300 && body?.status === 'ok') resolve(body);
        else resolve({ status: 'error', error: body?.error ?? `the upload failed (HTTP ${request.status})` });
      };
      request.onerror = () => resolve({ status: 'error', error: 'the upload could not reach the backend' });
      request.send(file);
    });
  },

  // Download an image from an `http(s)` address **through the backend**, which fetches it and streams
  // one JSON object per line while it does (`POST /api/vm-images/download`, `specs/qemu-vms-specs.md`
  // §1.5). The operator's browser never sees the bytes, so the progress is the *answer's* stream:
  // `{"state":"downloading","received":…,"total":…}` lines, then exactly one verdict —
  // `{"state":"done","status":"ok","image":{…}}` or `{"state":"error","status":"error","error":"…"}`.
  // A refusal that arrives before the stream (no url, a scheme that is not http/https, an id the
  // library already holds) is an ordinary error body with a sentence, so it is read as one.
  async downloadVmImage({ sessionId, url, kind, name, arch, machine, format, virtualSize, boot, code, notes, onProgress } = {}) {
    const request = { session_id: sessionId, url, kind, name };
    if (arch) request.arch = arch;
    if (machine) request.machine = machine;
    if (format) request.format = format;
    if (virtualSize) request.virtual_size = virtualSize;
    if (boot) request.boot = boot;
    if (code) request.code = code;
    if (notes) request.notes = notes;
    let response;
    try {
      response = await this.fetch(`${this.baseUrl}/api/vm-images/download`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(request),
      });
    } catch (err) {
      return { status: 'error', error: String(err?.message ?? err) };
    }
    if (!response || response.ok === false) {
      const body = await this._jsonAny(response);
      return body ?? { status: 'error', error: `the download could not start (HTTP ${response?.status ?? '?'})` };
    }
    const reader = response.body?.getReader?.();
    if (!reader) {
      return { status: 'error', error: 'this browser cannot read a streamed download' };
    }
    const decoder = new TextDecoder();
    let buffered = '';
    let verdict = null;
    const take = (line) => {
      const text = line.trim();
      if (!text) return;
      let event = null;
      try {
        event = JSON.parse(text);
      } catch {
        return;
      }
      if (event?.state === 'downloading') {
        onProgress?.({ received: Number(event.received) || 0, total: event.total == null ? null : Number(event.total) });
      } else if (event?.state === 'done' || event?.state === 'error') {
        verdict = event;
      }
    };
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        buffered += decoder.decode(value, { stream: true });
        let newline = buffered.indexOf('\n');
        while (newline >= 0) {
          take(buffered.slice(0, newline));
          buffered = buffered.slice(newline + 1);
          newline = buffered.indexOf('\n');
        }
      }
      take(buffered);
    } catch (err) {
      return { status: 'error', error: `the download was interrupted: ${String(err?.message ?? err)}` };
    }
    return verdict ?? { status: 'error', error: 'the download ended without an answer' };
  },

  // Correct one library item's **metadata** (`PATCH /api/vm-images/{id}`): the name, and the fields
  // the backend validates by kind (arch, machine, format, virtual_size, notes). Deliberately not the
  // kind and never the file — an edit is "what this item is called", not "replace its bytes"
  // (`MediaChanges` in `harness-qemu::images` carries neither).
  async updateVmImage(sessionId, imageId, changes = {}) {
    try {
      const body = await this._jsonAny(
        await this.fetch(`${this.baseUrl}/api/vm-images/${encodeURIComponent(imageId)}`, {
          method: 'PATCH',
          credentials: 'same-origin',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ session_id: sessionId, ...changes }),
        }),
      );
      if (body?.status === 'ok') await this.loadVmImages(sessionId);
      return body ?? { status: 'error', error: 'the image could not be saved' };
    } catch (err) {
      return { status: 'error', error: String(err?.message ?? err) };
    }
  },

  // Forget a library item (`DELETE /api/vm-images/{id}`). `force` is what the operator's
  // two-step confirmation sets: the dialog has already said which machines still name it.
  async deleteVmImage(sessionId, imageId, { force = true } = {}) {
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(
          `${this.baseUrl}/api/vm-images/${encodeURIComponent(imageId)}?session_id=${encodeURIComponent(sessionId ?? '')}&force=${force ? 'true' : 'false'}`,
          { method: 'DELETE', credentials: 'same-origin' },
        ),
      );
    } catch {
      body = null;
    }
    if (!body) return { status: 'error', error: 'the image could not be removed' };
    if (body.status === 'ok') await this.loadVmImages(sessionId);
    return body;
  },

  // `GET /api/vm-recipes?session_id=…[&arch=…]`: the recipes the recipes modal (and the New VM
  // form's recipe picker) works on. Nothing is cached: the modal is the one place they are edited,
  // and it reloads what it just changed.
  async loadVmRecipes(sessionId, arch = '') {
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(
          `${this.baseUrl}/api/vm-recipes?session_id=${encodeURIComponent(sessionId ?? '')}${arch ? `&arch=${encodeURIComponent(arch)}` : ''}`,
          { credentials: 'same-origin' },
        ),
      );
    } catch {
      body = null;
    }
    return body;
  },

  // One recipe, whole (`GET /api/vm-recipes/{id}`), for the edit form.
  async getVmRecipe(sessionId, recipeId) {
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(
          `${this.baseUrl}/api/vm-recipes/${encodeURIComponent(recipeId)}?session_id=${encodeURIComponent(sessionId ?? '')}`,
          { credentials: 'same-origin' },
        ),
      );
    } catch {
      body = null;
    }
    return body;
  },

  // `GET /api/vm-architectures?session_id=…`: the architectures **this host's QEMU** can run, each
  // with `present` — the list a recipe's `arch` is chosen from, derived from `qemu-system-*` rather
  // than hand-kept, so installing a package changes it without a restart.
  async loadVmArchitectures(sessionId) {
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(`${this.baseUrl}/api/vm-architectures?session_id=${encodeURIComponent(sessionId ?? '')}`, {
          credentials: 'same-origin',
        }),
      );
    } catch {
      body = null;
    }
    return body;
  },

  /// The `-machine` types this host's QEMU offers for one architecture
  /// (`GET /api/vm-machine-types`, from `qemu-system-<arch> -machine help`).
  ///
  /// The recipe dialog's Machine type field is a combo over these: the alternative is an operator
  /// remembering a board name, and a typo that fails only at the first start, deep inside QEMU. The
  /// answer is a property of the **host's QEMU binary**, not of a session or a workspace, so it is kept
  /// here for the life of the client — the harness caches it for the life of the process
  /// (`QemuManager::machine_types`), and this is the same idea one layer out: a dialog opening twice, or
  /// an architecture picker moving back and forth, is not a request each time.
  async loadVmMachineTypes(sessionId, arch) {
    const cached = this._machineTypes.get(arch);
    if (cached) return cached;
    let body = null;
    try {
      body = await this._jsonAny(
        await this.fetch(
          `${this.baseUrl}/api/vm-machine-types?session_id=${encodeURIComponent(sessionId ?? '')}&arch=${encodeURIComponent(arch ?? '')}`,
          { credentials: 'same-origin' },
        ),
      );
    } catch {
      body = null;
    }
    // Only a real answer is cached: a failed request is not "this host has no boards", and the next ask
    // should be a real one.
    if (body) this._machineTypes.set(arch, body);
    return body;
  },

  // Define a recipe (`POST /api/vm-recipes`). The id comes back derived from the name.
  async createVmRecipe(sessionId, recipe = {}) {
    return this._vmPost('/api/vm-recipes', { session_id: sessionId, recipe });
  },

  // Replace one (`PATCH /api/vm-recipes/{id}`). The id in the path is the file's name: an edit
  // changes what the recipe says, never which file it is.
  async updateVmRecipe(sessionId, recipeId, recipe = {}) {
    return this._vmSend('PATCH', `/api/vm-recipes/${encodeURIComponent(recipeId)}`, {
      session_id: sessionId,
      recipe,
    });
  },

  // Remove one (`DELETE /api/vm-recipes/{id}`).
  async deleteVmRecipe(sessionId, recipeId) {
    return this._vmSend(
      'DELETE',
      `/api/vm-recipes/${encodeURIComponent(recipeId)}?session_id=${encodeURIComponent(sessionId ?? '')}`,
    );
  },
};
