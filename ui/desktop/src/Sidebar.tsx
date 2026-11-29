import { createEffect, createSignal, For, on, onCleanup, Show } from "solid-js";
import { backend } from "@octopus/shared/backend.ts";
import type { Column, Section } from "@octopus/shared/generated.ts";
import { Glyph, statusWord } from "@octopus/shared/Glyph.tsx";
import { animateList } from "@octopus/shared/flip.ts";
import {
  dropHeader,
  isAway,
  isLanding,
  isLifted,
  isNesting,
  isSectionFolded,
  isSectionLifted,
  lift,
  lifting,
  liftSection,
} from "@octopus/shared/liftTasks.ts";
import { type Within } from "@octopus/shared/lift.ts";
import { desktopEvents } from "./backend";
import type { FloatPointer } from "./generated";
import { liftOnDrag } from "./lift";
import { Group } from "./Group";
import { swatchColor } from "@octopus/shared/tokens.ts";
import { commands, hint } from "@octopus/shared/commands.ts";
import { isMenuOpen, MenuHost, menuTrigger, onRightClick } from "@octopus/shared/Menu.tsx";
import { AddWorkspace, holdsKeyboard, isRenaming, RenameInput, startRename } from "@octopus/shared/SidebarControls.tsx";
import { ServerMenu } from "@octopus/shared/ServerMenu.tsx";
import { newTaskIn, SectionMenu, TaskMenu } from "@octopus/shared/TaskMenus.tsx";
import { Toast } from "@octopus/shared/Toast.tsx";
import { beat, holdsSidebar, offering } from "./FirstOpen";
import {
  isOpen,
  noWorkspaceAnywhere,
  openTask,
  report,
  scale,
  sections,
  servers,
  serverLabel,
  serverView,
  showSidebar,
  showBoard,
  isCollapsed,
  toggleCollapsed,
  togglePin,
  ui,
} from "@octopus/shared/state.ts";

const IN_SIDEBAR: Within = { stage: ".sidebar", list: ".groups", free: false };

/** The sidebar stays open while pinned, while no server holds a workspace, and through the first open. */
const held = () => ui.prefs.pinned || noWorkspaceAnywhere() || holdsSidebar();

/** The sidebar's rows and its sections' parts, which slide to where each change puts them. */
const ITEMS = ".wsh, .gh, .task, .drophint, .empty-state";

function SectionGroup(props: { section: string; column: Column }) {
  return (
    <Group class="group" section={props.section} column={props.column} counted={false}>
      {(row) => {
        let element!: HTMLDivElement;
        const id = `task:${row.key}`;
        const menu = () => <TaskMenu row={row} />;
        return (
          <div
            ref={element}
            class="task"
            classList={{
              sub: row.depth > 0,
              active: isOpen(row.key),
              lifting: isLifted(row.key),
              away: isAway(row.key),
              landing: isLanding(row.key),
              nest: isNesting(row.key),
              "menu-open": isMenuOpen(id),
            }}
            data-key={row.key}
            style={{ "--depth": row.depth }}
            tabindex="0"
            onClick={() => openTask(row.key)}
            onContextMenu={onRightClick(id, () => element, menu)}
            onKeyDown={(event) => event.key === "F2" && startRename("task", row.key)}
            {...liftOnDrag(IN_SIDEBAR, lift(row, props.section))}
          >
            <Glyph glyph={row.glyph} />
            <Show
              when={isRenaming("task", row.key)}
              fallback={
                <span class="tt" onDblClick={() => startRename("task", row.key)}>
                  {row.title}
                </span>
              }
            >
              <RenameInput value={row.title} apply={(title) => backend.taskRename(row.at, title)} />
            </Show>
            <Show when={row.glyph === "waking"}>
              <span class="st">{statusWord.waking}</span>
            </Show>
            <Show when={row.state !== props.column.state}>
              <span class="st">{row.state}</span>
            </Show>
            <span class="acts">
              <button class="mini more" title="task menu" {...menuTrigger(id, () => element, menu)}>
                ⋯
              </button>
            </span>
          </div>
        );
      }}
    </Group>
  );
}

function SectionGroups(props: { section: Section }) {
  let head!: HTMLDivElement;
  const name = () => props.section.name;
  const id = () => `section:${name()}`;
  const menu = () => <SectionMenu name={name()} />;
  const collapsed = () => isCollapsed(name()) || isSectionFolded(name());
  const header = dropHeader(name());
  return (
    <div
      class="ws"
      classList={{ closed: collapsed() }}
      data-section={name()}
      style={{ "--ws": swatchColor(props.section.swatch) }}
    >
      <div
        ref={head}
        class="wsh"
        classList={{ "menu-open": isMenuOpen(id()), lifting: isSectionLifted(name()), over: header.over() }}
        {...header.attributes}
        onClick={() => toggleCollapsed(name())}
        onContextMenu={(event) => onRightClick(id(), () => head, menu)(event)}
        {...liftOnDrag(IN_SIDEBAR, liftSection(name()))}
      >
        <span class="car">▼</span>
        <Show
          when={isRenaming("section", name())}
          fallback={
            <span
              class="name"
              onClick={(event) => {
                event.stopPropagation();
                showBoard(name());
              }}
              onDblClick={(event) => {
                event.stopPropagation();
                startRename("section", name());
              }}
            >
              {name()}
            </span>
          }
        >
          <RenameInput value={name()} apply={(renamed) => backend.sectionRename(name(), renamed)} />
        </Show>
        <span class="count">
          <Show when={props.section.waiting}>
            <span class="wait" title="waiting on you" />
          </Show>
          {props.section.live}
        </span>
        <span class="acts">
          <button
            class="mini"
            title="new task here"
            onClick={(event) => {
              event.stopPropagation();
              newTaskIn(name());
            }}
          >
            +
          </button>
          <button class="mini more" title="section menu" {...menuTrigger(id(), () => head, menu)}>
            ⋯
          </button>
        </span>
      </div>
      <div class="wsb">
        <div class="thread" />
        <For each={props.section.groups}>{(column) => <SectionGroup section={name()} column={column} />}</For>
        <Show when={props.section.live === 0}>
          <div class="empty-state">No live tasks.</div>
        </Show>
      </div>
    </div>
  );
}

/** Keyed by name, as every round trip refreshes each server's view. */
function ServerName(props: { name: string }) {
  let host!: HTMLSpanElement;
  const server = () => serverView(props.name);
  const id = `server:${props.name}`;
  const menu = () => <ServerMenu name={props.name} />;
  return (
    <span
      ref={host}
      class="host"
      classList={{ off: !server()?.reachable, "menu-open": isMenuOpen(id) }}
      title={server()?.problem ?? undefined}
      {...menuTrigger(id, () => host, menu)}
      onContextMenu={onRightClick(id, () => host, menu)}
    >
      <span class="dot" classList={{ off: !server()?.reachable }} />
      <Show when={isRenaming("server", props.name)} fallback={<span class="name">{serverLabel(props.name)}</span>}>
        <RenameInput value={props.name} apply={(name) => backend.serverRename(props.name, name)} />
      </Show>
    </span>
  );
}

/** Whether the pointer has been in the shown sidebar's column since the sidebar last showed. */
let entered = false;

/** Shows the sidebar under the pointer on the window's left edge, which the sidebar's column holds. */
export function revealUnderPointer() {
  entered = true;
  showSidebar(true);
}

/**
 * The unpinned sidebar goes once the pointer leaves its column, which runs from the window's left edge to the
 * sidebar's right edge, so a pointer resting on the edge that revealed it keeps it open. The app tells this layer where
 * the pointer is whenever it crosses into or out of the layer's input and whenever that input changes, so a pointer
 * that left before the column took it is still heard leaving. The sidebar goes only once the pointer has been in its
 * column, so ⌘\ shows it under a pointer elsewhere until the pointer passes through. It stays while it holds the
 * keyboard or a lifted task, or a modal is open, and goes when they let go if the pointer is off it then.
 */
function autohide(column: HTMLElement) {
  const [at, setAt] = createSignal<FloatPointer | null>(null);
  const unlisten = desktopEvents.floatPointer((point) => {
    if (!ui.sidebar) return;
    const zoom = scale(ui.prefs);
    setAt({ x: point.x / zoom, y: point.y / zoom });
  });
  onCleanup(() => unlisten.then((stop) => stop(), report));
  const inColumn = ({ x, y }: FloatPointer) => {
    const { offsetLeft: left, offsetTop: top, offsetWidth: width, offsetHeight: height } = column;
    return x >= left && x < left + width && y >= top && y < top + height;
  };
  const settled = () => ui.modal === null && !holdsKeyboard() && !lifting();
  createEffect(
    on(
      () => ui.sidebar,
      (shown) => {
        if (shown) return;
        entered = false;
        setAt(null);
      },
      { defer: true },
    ),
  );
  createEffect(() => {
    const point = at();
    if (!ui.sidebar || held() || point === null) return;
    if (inColumn(point)) entered = true;
    else if (entered && settled()) showSidebar(false);
  });
}

/**
 * The sidebar takes the pointer in its whole column and draws in its own box and shadow. While no server holds a
 * workspace it comes out on its own, unless the first open's tentacle is yet to pull it out.
 */
export function Sidebar(props: { floats: (aside: HTMLElement, column: HTMLElement) => void; shown: boolean }) {
  let column!: HTMLDivElement;
  createEffect(() => {
    if (noWorkspaceAnywhere() && !ui.sidebar && !["wake", "reach"].includes(beat())) showSidebar(true);
  });
  return (
    <div
      ref={(element) => {
        column = element;
        autohide(element);
      }}
      class="sidebar-column"
      classList={{ hidden: !props.shown }}
    >
      <aside
        ref={(aside) => props.floats(aside, column)}
        class="sidebar"
        classList={{ hidden: !props.shown, offering: offering() }}
      >
        <div class="sb-head">
          <div class="search" onClick={commands.search.run}>
            <span>Search</span>
            <kbd>{hint(commands.search)}</kbd>
          </div>
          <button class="icon" classList={{ on: ui.prefs.pinned }} title="pin" onClick={togglePin}>
            ⇤
          </button>
        </div>
        <div class="servers">
          <For each={servers().map((server) => server.name)}>{(name) => <ServerName name={name} />}</For>
          <button class="host add" title={commands.pairServer.label} onClick={commands.pairServer.run}>
            +
          </button>
        </div>
        <div class="groups" ref={animateList(ITEMS, { stretch: ".thread" })}>
          <For each={sections()}>{(section) => <SectionGroups section={section} />}</For>
          <AddWorkspace />
        </div>
        <MenuHost />
        <Toast />
      </aside>
    </div>
  );
}
