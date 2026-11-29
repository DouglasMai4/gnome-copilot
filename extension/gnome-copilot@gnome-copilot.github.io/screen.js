import Clutter from "gi://Clutter";
import Gio from "gi://Gio";
import GLib from "gi://GLib";
import GObject from "gi://GObject";
import Graphene from "gi://Graphene";
import Shell from "gi://Shell";
import St from "gi://St";

import * as Main from "resource:///org/gnome/shell/ui/main.js";
import * as Layout from "resource:///org/gnome/shell/ui/layout.js";
import { Spinner } from "resource:///org/gnome/shell/ui/animation.js";

import { errorMessage } from "./dbus.js";
import { VirtualInput, wait } from "./input.js";

Gio._promisify(Shell.Screenshot.prototype, "screenshot_stage_to_content");
Gio._promisify(Shell.Screenshot, "composite_to_stream");

const SETTLE = 300;
const LOCATE_ATTEMPTS = 3;
const LOCATE_RETRY = 700;
const TARGET_PREVIEW = 450;
const DRAG_THRESHOLD = 6;
const BOX_PAD_X = 4;
const BOX_PAD_Y = 2;
const FADE = 150;

function captureDir() {
  const dir = GLib.build_filenamev([
    GLib.get_user_runtime_dir(),
    "gnome-copilot",
  ]);
  GLib.mkdir_with_parents(dir, 0o700);
  return dir;
}

function intersects(a, b) {
  return (
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
  );
}

function joinLines(elements) {
  let text = "";
  let line = null;
  for (const e of [...elements].sort((a, b) => a.id - b.id)) {
    if (line !== null) text += e.line === line ? " " : "\n";
    text += e.text;
    line = e.line;
  }
  return text;
}

function pointerMonitor() {
  const index = global.display.get_current_monitor();
  const m =
    Main.layoutManager.monitors[index] ?? Main.layoutManager.primaryMonitor;
  return { index: m.index, x: m.x, y: m.y, w: m.width, h: m.height };
}

function clip(r, bounds) {
  const x = Math.max(bounds.x, r.x);
  const y = Math.max(bounds.y, r.y);
  const w = Math.min(bounds.x + bounds.w, r.x + r.w) - x;
  const h = Math.min(bounds.y + bounds.h, r.y + r.h) - y;
  return w > 16 && h > 16 ? { x, y, w, h } : null;
}

function frameRect(win) {
  const r = win.get_frame_rect();
  return { x: r.x, y: r.y, w: r.width, h: r.height };
}

function locateAreas(monitor) {
  const win = global.display.focus_window;
  const focused =
    win && !win.minimized && !win.is_skip_taskbar()
      ? clip(frameRect(win), monitor)
      : null;
  return focused ? [focused, monitor] : [monitor];
}

function windowRegions(rect) {
  const workspace = global.workspace_manager.get_active_workspace();
  return global.display
    .sort_windows_by_stacking(workspace.list_windows())
    .filter((w) => !w.minimized && w.showing_on_its_workspace())
    .reverse()
    .map((w) => clip(frameRect(w), rect))
    .filter(Boolean)
    .map((r) => [
      (r.x - rect.x) / rect.w,
      (r.y - rect.y) / rect.h,
      r.w / rect.w,
      r.h / rect.h,
    ]);
}

async function capture(rect) {
  const shooter = new Shell.Screenshot();
  const [content, scale] = await shooter.screenshot_stage_to_content();
  const texture = content.get_texture();
  const path = GLib.build_filenamev([
    captureDir(),
    `screen-${GLib.uuid_string_random()}.png`,
  ]);
  const file = Gio.File.new_for_path(path);
  const stream = file.replace(
    null,
    false,
    Gio.FileCreateFlags.PRIVATE | Gio.FileCreateFlags.REPLACE_DESTINATION,
    null,
  );
  try {
    await Shell.Screenshot.composite_to_stream(
      texture,
      Math.round(rect.x * scale),
      Math.round(rect.y * scale),
      Math.round(rect.w * scale),
      Math.round(rect.h * scale),
      scale,
      null,
      0,
      0,
      1,
      stream,
    );
  } finally {
    stream.close(null);
  }
  return { path, file, rect, content };
}

function toStage(element, rect) {
  const [fx, fy, fw, fh] = element.rect;
  return {
    ...element,
    x: rect.x + fx * rect.w,
    y: rect.y + fy * rect.h,
    w: fw * rect.w,
    h: fh * rect.h,
  };
}

async function withCapture(area, callback) {
  const shot = await capture(area);
  try {
    return await callback(shot);
  } finally {
    shot.file.delete_async(GLib.PRIORITY_DEFAULT, null).catch(() => {});
  }
}

const ActionButton = GObject.registerClass(
  class ActionButton extends St.Button {
    _init(icon, label, callback) {
      super._init({
        style_class: "screenshot-ui-type-button copilot-screen-action",
        can_focus: true,
        x_expand: true,
      });
      const box = new St.BoxLayout({
        orientation: Clutter.Orientation.VERTICAL,
        style_class: "icon-label-button-container",
      });
      box.add_child(
        typeof icon === "string"
          ? new St.Icon({ icon_name: icon })
          : new St.Icon({ gicon: icon }),
      );
      const text = new St.Label({
        text: label,
        x_align: Clutter.ActorAlign.CENTER,
      });
      box.add_child(text);
      this.set_child(box);
      this.label_actor = text;
      this.connect("clicked", callback);
    }
  },
);

const ScreenText = GObject.registerClass(
  {
    Signals: { ask: { param_types: [GObject.TYPE_STRING] } },
  },
  class ScreenText extends St.Widget {
    _init(content, monitor, askIcon) {
      super._init({
        reactive: true,
        can_focus: true,
        x: 0,
        y: 0,
        width: global.stage.width,
        height: global.stage.height,
      });
      this._elements = [];
      this._boxes = [];
      this._selected = new Set();
      this._drag = null;

      this.add_child(
        new Clutter.Actor({
          content,
          width: global.stage.width,
          height: global.stage.height,
          content_gravity: Clutter.ContentGravity.RESIZE_FILL,
        }),
      );
      this.add_child(
        new St.Widget({
          style_class: "copilot-screen-veil",
          width: global.stage.width,
          height: global.stage.height,
        }),
      );
      this._layer = new Clutter.Actor();
      this.add_child(this._layer);
      this._band = new St.Widget({
        style_class: "copilot-screen-band",
        visible: false,
      });
      this._layer.add_child(this._band);

      this._chrome = new St.Widget({ layout_manager: new Clutter.BinLayout() });
      this._chrome.add_constraint(
        new Layout.MonitorConstraint({ index: monitor.index }),
      );
      this.add_child(this._chrome);
      this._buildPanel(askIcon);
      this._setBusy(true, "Lendo a tela…");
    }

    _buildPanel(askIcon) {
      this._panel = new St.BoxLayout({
        style_class: "screenshot-ui-panel copilot-screen-panel",
        orientation: Clutter.Orientation.VERTICAL,
        x_align: Clutter.ActorAlign.CENTER,
        y_align: Clutter.ActorAlign.END,
        y_expand: true,
        reactive: true,
      });
      this._chrome.add_child(this._panel);

      const actions = new St.Widget({
        layout_manager: new Clutter.BoxLayout({
          spacing: 12,
          homogeneous: true,
        }),
      });
      this._panel.add_child(actions);
      this._copyButton = new ActionButton("edit-copy-symbolic", "Copiar", () =>
        this._copy(this._selectionText()),
      );
      this._allButton = new ActionButton(
        "edit-select-all-symbolic",
        "Copiar tudo",
        () => this._copy(joinLines(this._elements)),
      );
      this._askButton = new ActionButton(askIcon, "Perguntar", () => {
        const text = this._selectionText();
        this.close();
        this.emit("ask", text);
      });
      for (const b of [this._copyButton, this._allButton, this._askButton])
        actions.add_child(b);

      const status = new St.BoxLayout({
        style_class: "copilot-screen-status",
        x_align: Clutter.ActorAlign.CENTER,
      });
      this._spinner = new Spinner(16, { hideOnStop: true });
      status.add_child(this._spinner);
      this._hint = new St.Label({
        style_class: "copilot-screen-hint",
        y_align: Clutter.ActorAlign.CENTER,
      });
      status.add_child(this._hint);
      this._panel.add_child(status);

      const close = new St.Button({
        style_class: "screenshot-ui-close-button right",
        icon_name: "preview-close-symbolic",
        can_focus: true,
        accessible_name: "Fechar",
      });
      close.add_constraint(
        new Clutter.BindConstraint({
          source: this._panel,
          coordinate: Clutter.BindCoordinate.POSITION,
        }),
      );
      close.add_constraint(
        new Clutter.AlignConstraint({
          source: this._panel,
          align_axis: Clutter.AlignAxis.Y_AXIS,
          pivot_point: new Graphene.Point({ x: -1, y: 0.5 }),
          factor: 0,
        }),
      );
      close.add_constraint(
        new Clutter.AlignConstraint({
          source: this._panel,
          align_axis: Clutter.AlignAxis.X_AXIS,
          pivot_point: new Graphene.Point({ x: 0.5, y: -1 }),
          factor: 1,
        }),
      );
      close.connect("clicked", () => this.close());
      this._chrome.add_child(close);
      this._closeButton = close;
    }

    _setBusy(busy, hint) {
      if (busy) this._spinner.play();
      else this._spinner.stop();
      this._hint.text = hint;
      this._allButton.reactive = !busy && this._elements.length > 0;
      this._refreshButtons();
    }

    _refreshButtons() {
      const any = this._selected.size > 0;
      this._copyButton.reactive = any;
      this._askButton.reactive = any;
      if (this._elements.length)
        this._hint.text = any
          ? `${this._selected.size} ${this._selected.size === 1 ? "trecho selecionado" : "trechos selecionados"}`
          : "Toque nos textos ou arraste para selecionar";
    }

    open() {
      Main.layoutManager.uiGroup.add_child(this);
      this._grab = Main.pushModal(this, {
        actionMode: Shell.ActionMode.POPUP,
      });
      this.grab_key_focus();
      if (!St.Settings.get().enable_animations) return;
      this.opacity = 0;
      this.ease({
        opacity: 255,
        duration: FADE,
        mode: Clutter.AnimationMode.EASE_OUT_QUAD,
      });
    }

    close() {
      if (this._closed) return;
      this._closed = true;
      if (this._grab) Main.popModal(this._grab);
      this._grab = null;
      this.destroy();
    }

    get closed() {
      return this._closed === true;
    }

    showElements(elements) {
      this._elements = elements.filter((e) => e.text);
      for (const e of this._elements) {
        const box = new St.Widget({
          style_class: "copilot-screen-box",
          reactive: true,
          track_hover: true,
          x: e.x - BOX_PAD_X,
          y: e.y - BOX_PAD_Y,
          width: e.w + BOX_PAD_X * 2,
          height: e.h + BOX_PAD_Y * 2,
          accessible_name: e.text,
        });
        box.element = e;
        this._layer.insert_child_below(box, this._band);
        this._boxes.push(box);
      }
      this._setBusy(
        false,
        this._elements.length ? "" : "Não encontrei textos nesta tela",
      );
    }

    showError(message) {
      this._setBusy(false, message);
    }

    _setSelected(box, selected) {
      if (selected) {
        this._selected.add(box.element);
        box.add_style_pseudo_class("checked");
      } else {
        this._selected.delete(box.element);
        box.remove_style_pseudo_class("checked");
      }
    }

    _selectionText() {
      return joinLines(this._selected);
    }

    _copy(text) {
      if (!text) return;
      St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, text);
      this.close();
      Main.osdWindowManager.showAll(
        Gio.ThemedIcon.new("edit-copy-symbolic"),
        "Texto copiado",
        null,
        null,
      );
    }

    _boxAt(x, y) {
      return this._boxes.find((b) =>
        intersects({ x, y, w: 1, h: 1 }, b.element),
      );
    }

    _fromChrome(event) {
      const actor = global.stage.get_event_actor(event);
      return actor !== null && this._chrome.contains(actor);
    }

    _dimChrome(dim) {
      for (const actor of [this._panel, this._closeButton])
        actor.ease({
          opacity: dim ? 100 : 255,
          duration: 200,
          mode: Clutter.AnimationMode.EASE_OUT_QUAD,
        });
    }

    vfunc_button_press_event(event) {
      if (
        event.get_button() !== Clutter.BUTTON_PRIMARY ||
        this._fromChrome(event)
      )
        return Clutter.EVENT_PROPAGATE;
      const [x, y] = event.get_coords();
      this._drag = { x, y, moved: false, additive: this._additive(event) };
      return Clutter.EVENT_STOP;
    }

    vfunc_motion_event(event) {
      if (!this._drag) return Clutter.EVENT_PROPAGATE;
      const [x, y] = event.get_coords();
      const d = this._drag;
      if (!d.moved && Math.hypot(x - d.x, y - d.y) > DRAG_THRESHOLD) {
        d.moved = true;
        this._dimChrome(true);
      }
      if (d.moved) {
        d.rect = {
          x: Math.min(x, d.x),
          y: Math.min(y, d.y),
          w: Math.abs(x - d.x),
          h: Math.abs(y - d.y),
        };
        this._band.set_position(d.rect.x, d.rect.y);
        this._band.set_size(d.rect.w, d.rect.h);
        this._band.show();
      }
      return Clutter.EVENT_STOP;
    }

    vfunc_button_release_event(event) {
      const d = this._drag;
      if (!d) return Clutter.EVENT_PROPAGATE;
      this._drag = null;
      this._band.hide();
      if (d.moved) {
        this._dimChrome(false);
        if (!d.additive)
          for (const b of this._boxes) this._setSelected(b, false);
        for (const b of this._boxes)
          if (intersects(d.rect, b.element)) this._setSelected(b, true);
      } else {
        const box = this._boxAt(d.x, d.y);
        if (box) this._setSelected(box, !this._selected.has(box.element));
      }
      this._refreshButtons();
      return Clutter.EVENT_STOP;
    }

    _additive(event) {
      return (
        (event.get_state() &
          (Clutter.ModifierType.SHIFT_MASK |
            Clutter.ModifierType.CONTROL_MASK)) !==
        0
      );
    }

    vfunc_key_press_event(event) {
      const key = event.get_key_symbol();
      const ctrl =
        (event.get_state() & Clutter.ModifierType.CONTROL_MASK) !== 0;
      if (key === Clutter.KEY_Escape) {
        this.close();
        return Clutter.EVENT_STOP;
      }
      if (ctrl && (key === Clutter.KEY_a || key === Clutter.KEY_A)) {
        for (const b of this._boxes) this._setSelected(b, true);
        this._refreshButtons();
        return Clutter.EVENT_STOP;
      }
      if (ctrl && (key === Clutter.KEY_c || key === Clutter.KEY_C)) {
        this._copy(this._selectionText());
        return Clutter.EVENT_STOP;
      }
      return super.vfunc_key_press_event(event);
    }
  },
);

export class ScreenReader {
  constructor(client, askIcon) {
    this._client = client;
    this._askIcon = askIcon;
    this._input = new VirtualInput();
    this._overlay = null;
    this._target = null;
  }

  async readText(onAsk) {
    if (this._overlay) return;
    await wait(SETTLE);
    const monitor = pointerMonitor();
    let shot;
    try {
      shot = await capture(monitor);
    } catch (e) {
      Main.notifyError("Não foi possível capturar a tela", errorMessage(e));
      return;
    }
    const overlay = new ScreenText(shot.content, monitor, this._askIcon);
    this._overlay = overlay;
    overlay.connect("ask", (_o, text) => onAsk?.(text));
    overlay.connect("destroy", () => {
      if (this._overlay === overlay) this._overlay = null;
    });
    overlay.open();
    try {
      const reply = await this._client.describeScreen(
        shot.path,
        "full",
        windowRegions(shot.rect),
      );
      if (!overlay.closed)
        overlay.showElements(reply.elements.map((e) => toStage(e, shot.rect)));
    } catch (e) {
      if (!overlay.closed) overlay.showError(errorMessage(e));
    } finally {
      shot.file.delete_async(GLib.PRIORITY_DEFAULT, null).catch(() => {});
    }
  }

  async locate(target) {
    for (let attempt = 0; attempt < LOCATE_ATTEMPTS; attempt++) {
      if (attempt > 0) await wait(LOCATE_RETRY);
      for (const area of locateAreas(pointerMonitor())) {
        const found = await withCapture(area, async (shot) => {
          const reply = await this._client.locate(shot.path, target);
          return reply.element ? toStage(reply.element, shot.rect) : null;
        });
        if (found) return found;
      }
    }
    throw new Error(`Não encontrei “${target}” na tela`);
  }

  async click(target) {
    await wait(SETTLE);
    const element = await this.locate(target);
    await this._flash(element);
    await this._input.click(
      element.x + element.w / 2,
      element.y + element.h / 2,
    );
    return element;
  }

  async type(text) {
    await wait(SETTLE);
    this._input.type(text);
  }

  async press(keys) {
    await wait(SETTLE);
    this._input.press(keys);
  }

  async _flash(element) {
    const pad = 6;
    this._target?.destroy();
    const target = new St.Widget({
      style_class: "copilot-screen-target",
      x: element.x - pad,
      y: element.y - pad,
      width: element.w + pad * 2,
      height: element.h + pad * 2,
    });
    this._target = target;
    Main.layoutManager.uiGroup.add_child(target);
    await wait(TARGET_PREVIEW);
    target.ease({
      opacity: 0,
      duration: 250,
      mode: Clutter.AnimationMode.EASE_OUT_QUAD,
      onComplete: () => {
        target.destroy();
        if (this._target === target) this._target = null;
      },
    });
  }

  destroy() {
    this._overlay?.close();
    this._overlay = null;
    this._target?.destroy();
    this._target = null;
    this._input.destroy();
    this._input = null;
  }
}
