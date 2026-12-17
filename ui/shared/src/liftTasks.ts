import { createRoot, createSelector, createSignal } from "solid-js";
import { backend } from "./backend";
import { awaitArrival, followChange } from "./flip";
import { TASK_STATES, type Row, type TaskState, type TaskView } from "./generated";
import {
  chase,
  endLift,
  holdLift,
  LANDS_MS,
  type Point,
  raise,
  release,
  rest,
  type Spot,
  type Start,
  underWay,
} from "./lift";
import { curve, play, PROJECT_S, reduced, SNAPPY } from "./motion";
import { moveTo, placeAmong } from "./order";
import {
  account,
  arrange,
  arranged,
  model,
  orderSections,
  orderTasks,
  report,
  sectionView,
  sections,
  serverLabel,
  workspaces,
} from "./state";

/**
 * Where a lifted task would land: in a section, on a state's group or, with a null state, on the section's header,
 * keeping its own state; under `parent`, or at the root with null, ringing it when it `nests`; just before the sibling
 * `before`, or after every sibling with null. A `placed` landing is the user's, which the task order keeps.
 */
type Aim = {
  section: string;
  state: TaskState | null;
  parent: TaskView | null;
  nests: boolean;
  before: string | null;
  placed: boolean;
};

const sameLanding = (a: Aim | null, b: Aim | null) =>
  a?.section === b?.section &&
  a?.state === b?.state &&
  a?.parent?.key === b?.parent?.key &&
  a?.nests === b?.nests &&
  a?.before === b?.before;

/** Rows stay `away` from the first time the task heads to a state until it flies home, so the list shifts once at most. */
type Hand = {
  key: string;
  section: string;
  carried: string[];
  toward: Aim | null;
  away: boolean;
  dropped: boolean;
};
const [hand, setHand] = createSignal<Hand | null>(null);
const [landing, setLanding] = createSignal<string[]>([]);
const [heldSection, setHeldSection] = createSignal<{ name: string; folded: boolean } | null>(null);

const NEST_EDGE = 0.25;
/** How far past an edge the finger or pointer goes before what the lifted task would land on changes. */
const HOLD_PX = 4;
/** A hold that stays put leaves its section open. */
const FOLD_PX = 4;

export const isLifted = createRoot(() => createSelector(() => hand()?.key ?? null));
export const isAway = createRoot(() =>
  createSelector(
    () => {
      const held = hand();
      return held?.away ? held.carried : [];
    },
    (key: string, carried) => carried.includes(key),
  ),
);
export const isLanding = createRoot(() => createSelector(landing, (key: string, keys) => keys.includes(key)));
export const isNesting = createRoot(() =>
  createSelector(() => {
    const held = hand();
    return held === null || held.dropped || !held.toward?.nests ? null : (held.toward.parent?.key ?? null);
  }),
);

export const isSectionLifted = (name: string) => heldSection()?.name === name;
export const isSectionFolded = (name: string) => {
  const held = heldSection();
  return held?.name === name && held.folded;
};

export const lifting = () => hand() !== null || heldSection() !== null;

export const liftsIn = (section: string) => {
  const held = hand();
  return held?.section === section && (!held.dropped || held.toward !== null);
};

const aimedAt = (section: string, state: TaskState | null) => {
  const held = hand();
  const toward = held?.dropped ? null : held?.toward;
  return toward?.section === section && toward.state === state && !toward.nests;
};

export const dropTarget = (section: string, state: TaskState) => ({
  over: () => aimedAt(section, state),
  attributes: { "data-drop-section": section, "data-drop-state": state },
});

export const dropHeader = (section: string) => ({
  over: () => aimedAt(section, null),
  attributes: { "data-drop-header": section },
});

/** The workspace a task of `server` refiles into when dropped on `section`, which it lacks without one there. */
const workspaceIn = (section: string, server: string) =>
  workspaces().find((workspace) => workspace.name === section && workspace.server === server);

const stateOf = (element: Element | null | undefined) =>
  TASK_STATES.find((state) => state === element?.closest<HTMLElement>("[data-state]")?.dataset.state);

const footprint = (element: HTMLElement) => element.offsetHeight + parseFloat(getComputedStyle(element).marginTop);

/** Whether `a` lists before `b` where neither was dragged into place: by the task order, then by title. */
function sortsBefore(a: Row, b: Row) {
  const order = account().settings.task_order;
  const rank = (row: Row) => {
    const at = order.indexOf(row.key);
    return at < 0 ? order.length : at;
  };
  const key = (row: Row) => [rank(row), row.title.toLowerCase(), row.at.server, row.at.task] as const;
  const [left, right] = [key(a), key(b)];
  const differs = left.findIndex((part, nth) => part !== right[nth]);
  return differs >= 0 && left[differs]! < right[differs]!;
}

/** The task order with every task a reached server no longer holds left out. */
const heldOrder = () =>
  account().settings.task_order.filter(
    (key) => model.tasks[key] !== undefined || model.unread.some((server) => key.startsWith(`${server}/`)),
  );

const inside = ({ x, y }: Point, box: DOMRect, margin = 0) =>
  x >= box.left - margin && x < box.right + margin && y >= box.top - margin && y < box.bottom + margin;

type Zone = "before" | "nest" | "after";

export const lift =
  (row: Row, section: string): Start =>
  (element, from, surface) => {
    const { list, free, throws, covered, zoom, feel } = surface;
    endLift();
    const rowsOf = (state: TaskState | undefined, of = section) => {
      const shown = sectionView(of);
      return (free ? shown?.columns : shown?.groups)?.find((each) => each.state === state)?.rows ?? [];
    };
    const own = rowsOf(stateOf(element));
    const after = own.slice(own.findIndex((each) => each.key === row.key) + 1);
    const outside = after.findIndex((each) => each.depth <= row.depth);
    const subtasks = outside < 0 ? after : after.slice(0, outside);
    const keys = [row.key, ...subtasks.map((each) => each.key)];
    const carried = keys
      .map((key) => list.querySelector<HTMLElement>(`[data-key="${CSS.escape(key)}"]`))
      .filter((each) => each !== null);
    const room = carried.reduce((height, each) => height + footprint(each), 0);
    const margin = parseFloat(getComputedStyle(element).marginTop) * zoom;
    const parent = model.tasks[row.key]?.task.parent ?? null;
    /** The task's own place takes no drop until its rows give it up. */
    const onOwnPlace = (at: Point) => carried.some((each) => inside(at, each.getBoundingClientRect()));
    const parented = parent !== null;

    const { ghost, origin, motion, fly, follow } = raise(element, surface);
    setHand({ key: row.key, section, carried: keys, toward: null, away: false, dropped: false });
    const takeOver = () => {
      ghost.remove();
      closeGap();
      end();
    };
    const end = () => {
      if (!release(takeOver)) return;
      setLanding([]);
      setHand(null);
    };
    holdLift(takeOver);

    /** Where an item of the list lays out, without the slide it may be in the middle of. */
    const restingBox = (item: HTMLElement) => {
      const box = item.getBoundingClientRect();
      if (item.getAnimations().length === 0) return box;
      const { left, top } = rest(item, zoom);
      return new DOMRect(left, top, box.width, box.height);
    };
    const shownIn = (selector: string, within: ParentNode) =>
      [...within.querySelectorAll<HTMLElement>(selector)].filter(
        (each) => !each.matches(".ghost, .flip-ghost") && each.getClientRects().length > 0,
      );
    /** The tasks beside one another under `under`, or at the root with null, in a list without the lifted ones. */
    const siblingsIn = (rows: Row[], under: TaskView | null) => {
      if (under === null) return rows.filter((each) => each.depth === 0 && !keys.includes(each.key));
      const at = rows.findIndex((each) => each.key === under.key);
      const block = rows.slice(at + 1);
      const ends = block.findIndex((each) => each.depth <= rows[at]!.depth);
      return (ends < 0 ? block : block.slice(0, ends)).filter(
        (each) => each.depth === rows[at]!.depth + 1 && !keys.includes(each.key),
      );
    };
    const landsAmong = (siblings: Row[]) => siblings.find((each) => sortsBefore(row, each))?.key ?? null;
    /** The key of the task after the lifted one under its parent in `rows`, null when it is the last, or undefined. */
    const nextSibling = (rows: Row[]) => {
      const at = rows.findIndex((each) => each.key === row.key);
      if (at < 0) return undefined;
      const later = rows.slice(at + 1);
      const ends = later.findIndex((each) => each.depth < rows[at]!.depth);
      return (ends < 0 ? later : later.slice(0, ends)).find((each) => each.depth === rows[at]!.depth)?.key ?? null;
    };
    /** Whether a drop on `aim` would leave the task where it is. */
    const stays = (aim: Aim) =>
      aim.section === section &&
      aim.state === stateOf(element) &&
      (aim.parent?.task.id ?? null) === parent &&
      nextSibling(rowsOf(aim.state ?? undefined, aim.section)) === aim.before;
    const elsewhere = (other: string) => other !== section && !free && workspaceIn(other, row.at.server) !== undefined;
    const takes = (into: string) => into === section || elsewhere(into);

    let held: { key: string; zone: Zone } | null = null;
    const zoneOf = (at: Point, box: DOMRect, key: string, was: typeof held): Zone => {
      const hold = was?.key === key ? was.zone : null;
      const slack = HOLD_PX * zoom;
      const top = box.top + box.height * NEST_EDGE + (hold === "before" ? slack : hold === "nest" ? -slack : 0);
      const bottom = box.bottom - box.height * NEST_EDGE - (hold === "after" ? slack : hold === "nest" ? -slack : 0);
      return at.y < top ? "before" : at.y >= bottom ? "after" : "nest";
    };
    const besideOrUnder = (anchor: HTMLElement, zone: Zone): Aim | null => {
      const view = model.tasks[anchor.dataset.key ?? ""];
      const state = stateOf(anchor);
      if (view === undefined || state === undefined || view.at.server !== row.at.server) return null;
      const rows = rowsOf(state, view.section);
      if (zone === "nest") {
        const fits = view.section === section && view.task.id !== parent;
        const lands = landsAmong(siblingsIn(rows, view));
        return fits ? { section, state, parent: view, nests: true, before: lands, placed: false } : null;
      }
      const shown = rows.find((each) => each.key === view.key);
      const under = shown && shown.depth > 0 ? (model.tasks[`${view.at.server}/${view.task.parent}`] ?? null) : null;
      if (under === null ? !takes(view.section) : view.section !== section) return null;
      const siblings = siblingsIn(rows, under);
      const before =
        zone === "before" ? view.key : (siblings[siblings.findIndex((each) => each.key === view.key) + 1]?.key ?? null);
      return { section: view.section, state, parent: under, nests: false, before, placed: true };
    };
    const onGroup = (group: HTMLElement): Aim | null => {
      const into = group.dataset.dropSection;
      const state = TASK_STATES.find((candidate) => candidate === group.dataset.dropState);
      if (into === undefined || state === undefined || !takes(into)) return null;
      if (into === section && state === row.state && !parented) return null;
      const lands = landsAmong(siblingsIn(rowsOf(state, into), null));
      return { section: into, state, parent: null, nests: false, before: lands, placed: false };
    };
    const targetAt = (at: Point): { aim: Aim; element: HTMLElement } | null => {
      const was = held;
      held = null;
      if (covered(at) || onOwnPlace(at)) return null;
      const current = hand()?.toward ?? null;
      if (current !== null && gap !== null && inside(at, gapBox(gap))) {
        held = was;
        return { aim: current, element: gap.target };
      }
      const anchor = shownIn("[data-key]", list).find(
        (each) => model.tasks[each.dataset.key ?? ""] !== undefined && inside(at, restingBox(each)),
      );
      if (anchor) {
        const zone = zoneOf(at, restingBox(anchor), anchor.dataset.key!, was);
        const aim = besideOrUnder(anchor, zone);
        if (aim === null || stays(aim)) return null;
        held = { key: anchor.dataset.key!, zone };
        return { aim, element: anchor };
      }
      const header = shownIn("[data-drop-header]", list).find((each) => inside(at, restingBox(each)));
      const headed = header?.dataset.dropHeader;
      if (header && headed !== undefined) {
        if (!elsewhere(headed)) return null;
        const aim = { section: headed, state: null, parent: null, nests: false, before: null, placed: false };
        return { aim, element: header };
      }
      const group = shownIn("[data-drop-state]", document).find((each) => inside(at, each.getBoundingClientRect()));
      const aim = group && onGroup(group);
      return group && aim ? { aim, element: group } : null;
    };

    let gap: { element: HTMLElement; side: "marginTop" | "paddingBottom"; target: HTMLElement } | null = null;
    /** Where the open gap shows, which keeps what the lifted task would land on while the finger is over it. */
    const gapBox = ({ element: opened, side }: NonNullable<typeof gap>) => {
      const box = opened.getBoundingClientRect();
      const listBox = list.getBoundingClientRect();
      if (side === "marginTop") {
        const top = restingBox(opened).top;
        return new DOMRect(listBox.left, top - room * zoom, listBox.width, room * zoom);
      }
      const style = getComputedStyle(opened);
      const bottom = box.bottom - (parseFloat(style.paddingBottom) - room + parseFloat(style.borderBottomWidth)) * zoom;
      return new DOMRect(listBox.left, bottom - room * zoom, listBox.width, room * zoom);
    };
    const ownPlace = () => rest(element, zoom);
    let slot = ownPlace;
    const closeGap = () => {
      if (gap) gap.element.style[gap.side] = "";
      [gap, slot] = [null, ownPlace];
    };
    const below = (under: HTMLElement) => {
      slot = () => ({
        left: free ? rest(under, zoom).left : origin.left,
        top: rest(under, zoom).top + under.offsetHeight * zoom,
      });
    };
    const openGap = ({ section: into, state, parent: under, before }: Aim, target: HTMLElement) => {
      const group = list.querySelector<HTMLElement>(`[data-state="${state}"][data-drop-section="${CSS.escape(into)}"]`);
      if (group === null) return;
      const hint = group.querySelector(".drophint");
      if (hint)
        return void (slot = () => ({ left: free ? rest(hint, zoom).left : origin.left, top: rest(hint, zoom).top }));
      const rowElement = (key: string) => group.querySelector<HTMLElement>(`[data-key="${CSS.escape(key)}"]`);
      const rows = rowsOf(state ?? undefined, into);
      const first = rows[0] && rowElement(rows[0].key);
      const left = () => (free && first ? rest(first, zoom).left : origin.left);
      const block = rows.findIndex((each) => each.key === under?.key);
      const past =
        block < 0
          ? undefined
          : rows.slice(block + 1).find((each) => !keys.includes(each.key) && each.depth <= rows[block]!.depth);
      const nextElement = before !== null ? rowElement(before) : past && rowElement(past.key);
      if (nextElement) {
        gap = { element: nextElement, side: "marginTop", target };
        nextElement.style.marginTop = `${parseFloat(getComputedStyle(nextElement).marginTop) + room}px`;
        slot = () => ({ left: left(), top: rest(nextElement, zoom).top - room * zoom });
      } else {
        const style = getComputedStyle(group);
        const tail = parseFloat(style.paddingBottom) + parseFloat(style.borderBottomWidth) + room;
        gap = { element: group, side: "paddingBottom", target };
        group.style.paddingBottom = `${parseFloat(style.paddingBottom) + room}px`;
        slot = () => ({ left: left(), top: group.getBoundingClientRect().bottom - tail * zoom + margin });
      }
    };

    const aim = (target: { aim: Aim; element: HTMLElement } | null, dropped: boolean) => {
      const was = hand();
      if (was === null) return;
      const toward = target?.aim ?? null;
      const turned = !sameLanding(toward, was.toward);
      if (!turned && dropped === was.dropped) return;
      if (turned) closeGap();
      setHand({
        ...was,
        toward: turned ? toward : was.toward,
        dropped,
        away: was.away || (toward !== null && !toward.nests),
      });
      const thins =
        target !== null &&
        (!list.contains(target.element) || target.aim.state === null || (target.aim.nests && !dropped));
      ghost.classList.toggle("aiming", thins);
      if (target !== null && turned) {
        if (target.aim.nests) below(target.element);
        else if (target.aim.state !== null) openGap(target.aim, target.element);
      }
      followChange(list);
      if (toward !== null && turned && !dropped) feel("select");
    };
    let last = from;
    const pointer = chase((at) => {
      follow(at, from, (free ? surface.stage : list).getBoundingClientRect(), free ? "anywhere" : "column");
      aim(targetAt(at), false);
    });

    const home = () => {
      pointer.stop();
      setLanding([]);
      aim(null, true);
      setHand((held) => held && { ...held, away: false });
      ghost.classList.remove("up");
      const finish = () => {
        ghost.remove();
        end();
      };
      if (reduced() || !element.isConnected) return finish();
      void fly(ownPlace()).then((arrived) => arrived && finish());
    };
    const placed = (toward: Aim) => {
      const under = toward.parent?.task.id ?? null;
      const inPlace = () => nextSibling(rowsOf(toward.state ?? undefined, toward.section)) === toward.before;
      return (arrival: HTMLElement) => {
        const now = model.tasks[row.key];
        return (
          stateOf(arrival) === (toward.state ?? row.state) &&
          now?.section === toward.section &&
          (now.task.parent ?? null) === under &&
          (!toward.placed || inPlace())
        );
      };
    };
    const land = (toward: Aim) => {
      setLanding(keys);
      ghost.classList.remove("up");
      let [arrived, settled] = [false, false];
      const show = () => {
        if (!arrived || !settled || !underWay(takeOver)) return;
        ghost.remove();
        end();
        for (const key of keys.slice(1)) {
          const subtask = list.querySelector(`[data-key="${CSS.escape(key)}"]`);
          if (subtask) play(subtask, [{ opacity: 0 }, { opacity: 1 }], SNAPPY);
        }
      };
      const settle = (spot: Spot) =>
        void fly(spot).then((there) => {
          settled = there;
          show();
        });
      settle(slot());
      const stop = awaitArrival(row.key, placed(toward), (arrival) => {
        if (!underWay(takeOver)) return;
        arrived = true;
        closeGap();
        setHand((held) => held && { ...held, carried: [] });
        settle(arrival.getBoundingClientRect());
      });
      return () => {
        if (arrived) return;
        stop();
        home();
      };
    };
    const into = (tab: Element, toward: Aim) => {
      const box = tab.getBoundingClientRect();
      void fly({
        left: box.left + box.width / 2 - origin.width / 2,
        top: box.top + box.height / 2 - origin.height / 2,
      });
      const shrink = ghost.animate([{ opacity: 0, scale: 0.3 }], curve(SNAPPY));
      shrink.finished.then(
        () => ghost.remove(),
        () => ghost.remove(),
      );
      let arrived = false;
      const stop = awaitArrival(row.key, placed(toward), () => {
        arrived = true;
        end();
      });
      return () => {
        if (arrived) return;
        stop();
        end();
        followChange(list);
      };
    };
    const remember = ({ section: into, state, parent: under, before }: Aim) => {
      const siblings = siblingsIn(rowsOf(state ?? undefined, into), under).map((each) => each.key);
      const at = before === null ? siblings.length : siblings.indexOf(before);
      return orderTasks(placeAmong(heldOrder(), [...siblings.slice(0, at), row.key, ...siblings.slice(at)], row.key));
    };
    const send = async (toward: Aim) => {
      if (toward.placed) await remember(toward);
      if (toward.parent !== null) {
        if (toward.parent.task.id !== parent) await backend.taskSetParent(row.at, toward.parent.at);
        return;
      }
      const refiled = toward.section === section ? null : workspaceIn(toward.section, row.at.server);
      if (refiled === undefined) throw `${serverLabel(row.at.server)} holds no ${toward.section} workspace`;
      if (parented) await backend.taskSetParent(row.at, null);
      if (refiled !== null) await backend.taskSetWorkspace(row.at, refiled.workspace);
      if (toward.state !== null && toward.state !== row.state) await backend.taskMove(row.at, toward.state);
    };

    const projected = () => {
      const speed = motion.velocity();
      const bounds = (free ? surface.stage : list).getBoundingClientRect();
      return {
        x: Math.min(Math.max(last.x + speed.x * zoom * PROJECT_S, bounds.left + 1), bounds.right - 1),
        y: Math.min(Math.max(last.y + speed.y * zoom * PROJECT_S, bounds.top + 1), bounds.bottom - 1),
      };
    };

    return {
      move: (to) => {
        last = to;
        pointer.move(to);
      },
      drop: () => {
        pointer.stop();
        const target = targetAt(throws ? projected() : last);
        if (target === null) return home();
        aim(target, true);
        feel("drop");
        const lands = target.aim.state !== null && list.contains(target.element);
        const refused = lands ? land(target.aim) : into(target.element, target.aim);
        let failed = false;
        const fail = () => {
          if (failed || !underWay(takeOver)) return;
          failed = true;
          refused();
        };
        setTimeout(fail, LANDS_MS);
        send(target.aim).catch((error) => {
          fail();
          report(error);
        });
      },
      cancel: home,
    };
  };

export const liftSection =
  (name: string): Start =>
  (element, from, surface) => {
    const { list, covered, zoom } = surface;
    endLift();
    const order = sections().map((section) => section.name);
    const { ghost, fly, follow } = raise(element, surface);
    setHeldSection({ name, folded: false });
    const finish = () => {
      ghost.remove();
      end();
    };
    const end = () => {
      if (!release(finish)) return;
      arrange(null);
      setHeldSection(null);
      followChange(list);
    };
    holdLift(finish);

    const arrangeAt = (center: number) => {
      const above = [...list.querySelectorAll<HTMLElement>("[data-section]")].filter((section) => {
        const box = section.getBoundingClientRect();
        return section.dataset.section !== name && box.top + box.height / 2 < center;
      });
      const next = moveTo(order, name, above.length);
      const now = arranged() ?? order;
      if (next.some((each, nth) => each !== now[nth])) arrange(next);
    };
    let last = from;
    const pointer = chase((at) => {
      follow(at, from, list.getBoundingClientRect(), "column");
      if (!heldSection()?.folded && Math.abs(at.y - from.y) >= FOLD_PX) {
        setHeldSection({ name, folded: true });
        followChange(list);
      }
      const box = ghost.getBoundingClientRect();
      arrangeAt(box.top + box.height / 2);
    });

    const settle = (saved: Promise<unknown>) => {
      pointer.stop();
      ghost.classList.remove("up");
      if (reduced()) return void saved.then(finish);
      void Promise.all([fly(rest(element, zoom)), saved]).then(([arrived]) => arrived && finish());
    };
    const home = () => {
      arrange(null);
      settle(Promise.resolve());
    };
    const overList = (at: Point) => {
      const box = list.getBoundingClientRect();
      return !covered(at) && at.x >= box.left && at.x < box.right && at.y >= box.top && at.y < box.bottom;
    };

    return {
      move: (to) => {
        last = to;
        pointer.move(to);
      },
      drop: () => {
        const moved = arranged();
        if (moved === null || !overList(last)) return home();
        surface.feel("drop");
        settle(orderSections(placeAmong(account().settings.section_order, moved, name)));
      },
      cancel: home,
    };
  };
