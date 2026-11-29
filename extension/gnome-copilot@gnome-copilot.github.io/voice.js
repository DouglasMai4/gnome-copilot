import * as Main from "resource:///org/gnome/shell/ui/main.js";
import * as Signals from "resource:///org/gnome/shell/misc/signals.js";

import { errorMessage } from "./dbus.js";
import { VirtualInput } from "./input.js";

export const Mode = Object.freeze({
  COMMAND: "command",
  DICTATION: "dictation",
});

export class Voice extends Signals.EventEmitter {
  constructor(client) {
    super();
    this._client = client;
    this._mode = null;
    this._busy = false;
    this._input = new VirtualInput();
  }

  get mode() {
    return this._mode;
  }

  toggle(mode) {
    if (this._busy) return;
    if (this._mode) this.finish();
    else this._start(mode);
  }

  async _start(mode) {
    this._busy = true;
    try {
      await this._client.listen();
      this._setMode(mode);
    } catch (e) {
      Main.notifyError("Não foi possível ouvir", errorMessage(e));
    } finally {
      this._busy = false;
    }
  }

  async finish() {
    const mode = this._mode;
    if (!mode || this._busy) return;
    this._busy = true;
    this._setMode(null);
    try {
      const { text } = await this._client.transcribe();
      if (!text) return;
      if (mode === Mode.DICTATION) this._input.type(`${text} `);
      else this.emit("command", text);
    } catch (e) {
      Main.notifyError("A transcrição falhou", errorMessage(e));
    } finally {
      this._busy = false;
    }
  }

  cancel() {
    if (!this._mode) return;
    this._setMode(null);
    this._client.cancelListening();
  }

  _setMode(mode) {
    this._mode = mode;
    this.emit("changed", mode);
  }

  destroy() {
    this.cancel();
    this.disconnectAll();
    this._input.destroy();
    this._input = null;
  }
}
