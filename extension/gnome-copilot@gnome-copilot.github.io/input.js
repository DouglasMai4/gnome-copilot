import Clutter from "gi://Clutter";
import GLib from "gi://GLib";

import * as Main from "resource:///org/gnome/shell/ui/main.js";

const CLICK_HOLD = 60;
const FOCUS_SETTLE = 120;
const MOVE_ATTEMPTS = 3;
const MOVE_SETTLE = 16;

const KEYVALS = {
  ctrl: Clutter.KEY_Control_L,
  control: Clutter.KEY_Control_L,
  alt: Clutter.KEY_Alt_L,
  shift: Clutter.KEY_Shift_L,
  super: Clutter.KEY_Super_L,
  enter: Clutter.KEY_Return,
  return: Clutter.KEY_Return,
  escape: Clutter.KEY_Escape,
  esc: Clutter.KEY_Escape,
  tab: Clutter.KEY_Tab,
  space: Clutter.KEY_space,
  backspace: Clutter.KEY_BackSpace,
  delete: Clutter.KEY_Delete,
  up: Clutter.KEY_Up,
  down: Clutter.KEY_Down,
  left: Clutter.KEY_Left,
  right: Clutter.KEY_Right,
  home: Clutter.KEY_Home,
  end: Clutter.KEY_End,
  page_up: Clutter.KEY_Page_Up,
  page_down: Clutter.KEY_Page_Down,
};

function now() {
  return GLib.get_monotonic_time();
}

export function wait(ms) {
  return new Promise((resolve) =>
    GLib.timeout_add(GLib.PRIORITY_DEFAULT, ms, () => {
      resolve();
      return GLib.SOURCE_REMOVE;
    }),
  );
}

function keyval(name) {
  if (KEYVALS[name]) return KEYVALS[name];
  const fn = /^f(\d{1,2})$/.exec(name);
  if (fn && Number(fn[1]) >= 1 && Number(fn[1]) <= 12)
    return Clutter.KEY_F1 + Number(fn[1]) - 1;
  if ([...name].length === 1)
    return Clutter.unicode_to_keysym(name.codePointAt(0));
  throw new Error(`Tecla desconhecida: ${name}`);
}

export class VirtualInput {
  constructor() {
    const seat = global.stage.context.get_backend().get_default_seat();
    this._keyboard = seat.create_virtual_device(
      Clutter.InputDeviceType.KEYBOARD_DEVICE,
    );
    this._pointer = seat.create_virtual_device(
      Clutter.InputDeviceType.POINTER_DEVICE,
    );
  }

  type(text) {
    if (Main.inputMethod.currentFocus) {
      Main.inputMethod.commit(text);
      return;
    }
    for (const char of text) {
      const value = Clutter.unicode_to_keysym(char.codePointAt(0));
      this._keyboard.notify_keyval(now(), value, Clutter.KeyState.PRESSED);
      this._keyboard.notify_keyval(now(), value, Clutter.KeyState.RELEASED);
    }
  }

  press(keys) {
    const values = String(keys)
      .toLowerCase()
      .split(/[+\s]+/)
      .filter(Boolean)
      .map(keyval);
    if (!values.length) throw new Error("Nenhuma tecla informada");
    for (const value of values)
      this._keyboard.notify_keyval(now(), value, Clutter.KeyState.PRESSED);
    for (const value of values.reverse())
      this._keyboard.notify_keyval(now(), value, Clutter.KeyState.RELEASED);
  }

  async _moveTo(x, y) {
    for (let attempt = 0; attempt < MOVE_ATTEMPTS; attempt++) {
      this._pointer.notify_absolute_motion(now(), x, y);
      await wait(MOVE_SETTLE);
      const [px, py] = global.get_pointer();
      if (Math.abs(px - x) <= 1 && Math.abs(py - y) <= 1) return true;
    }
    return false;
  }

  async click(x, y) {
    if (!(await this._moveTo(Math.round(x), Math.round(y))))
      throw new Error("Não consegui levar o ponteiro até o alvo");
    await wait(FOCUS_SETTLE);
    this._pointer.notify_absolute_motion(now(), Math.round(x), Math.round(y));
    await wait(MOVE_SETTLE);
    this._pointer.notify_button(
      now(),
      Clutter.BUTTON_PRIMARY,
      Clutter.ButtonState.PRESSED,
    );
    await wait(CLICK_HOLD);
    this._pointer.notify_button(
      now(),
      Clutter.BUTTON_PRIMARY,
      Clutter.ButtonState.RELEASED,
    );
  }

  destroy() {
    this._keyboard = null;
    this._pointer = null;
  }
}
