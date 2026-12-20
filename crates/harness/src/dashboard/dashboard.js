"use strict";

(() => {
    const interval = Math.max(1, Number(document.body.dataset.refresh)) * 1000;
    const token = new URLSearchParams(location.search).get("t");
    const sections = new Map(Array.from(document.querySelectorAll("[data-section]"),
        node => [node.dataset.section, node]));
    let validator = "";
    let current = null;
    let timer;
    let polling = false;

    // With site data blocked every localStorage call throws; a choice then lasts this page only.
    const stored = {
        get(name) {
            try {
                return localStorage.getItem(name);
            } catch {
                return null;
            }
        },
        set(name, value) {
            try {
                if (value) localStorage.setItem(name, value);
                else localStorage.removeItem(name);
            } catch {
                // The choice then holds until the page reloads.
            }
        },
    };

    // Each step runs whatever the others do: one that throws must not stop the rest, or the page.
    function runEach(...steps) {
        for (const step of steps) {
            try {
                step();
            } catch (error) {
                console.warn("Dashboard step failed", error);
            }
        }
    }

    function url(path) {
        const address = new URL(path, location.origin);
        address.searchParams.set("t", token);
        return address;
    }

    function key(node) {
        return node.dataset?.key || node.nodeName + " " + (node.classList?.[0] || "");
    }

    function patchChildren(parent, source) {
        const siblings = new Map();
        for (const child of parent.childNodes) {
            const id = key(child);
            if (!siblings.has(id)) siblings.set(id, []);
            siblings.get(id).push(child);
        }
        // Absolute positions and SVG paths determine diagram order. Reparenting restarts CSS animations.
        const positioned = parent.matches(".flow-canvas,.flow-edges");
        let cursor = parent.firstChild;
        for (const fresh of Array.from(source.childNodes)) {
            const current = siblings.get(key(fresh))?.shift();
            if (!current) {
                if (positioned && fresh.matches?.(".fcard,.fedge") && !fresh.matches(".moved,.late")) {
                    fresh.classList.add("fresh");
                }
                parent.insertBefore(fresh, positioned ? null : cursor);
                continue;
            }
            if (!positioned && current !== cursor) parent.insertBefore(current, cursor);
            cursor = current.nextSibling;
            // The script owns these (the zone picker); the server's copy is only their empty start.
            if (current.isEqualNode(fresh) || current.dataset?.keep !== undefined) continue;
            if (current.nodeType === Node.TEXT_NODE) {
                current.data = fresh.data;
                continue;
            }
            if (current.matches(".fcard") &&
                    (current.style.left !== fresh.style.left || current.style.top !== fresh.style.top)) {
                const dx = parseFloat(current.style.left) - parseFloat(fresh.style.left);
                const dy = parseFloat(current.style.top) - parseFloat(fresh.style.top);
                fresh.classList.remove("fresh", "moved");
                if (!matchMedia("(prefers-reduced-motion: reduce)").matches) {
                    current.animate([{transform: `translate(${dx}px, ${dy}px)`}, {transform: "none"}],
                        {duration: 1100, easing: "cubic-bezier(.2,.7,.2,1)"});
                }
            } else if (current.matches(".fcard,.fedge") && current.style.left === fresh.style.left &&
                    current.style.top === fresh.style.top && current.getAttribute("d") === fresh.getAttribute("d")) {
                for (const name of ["fresh", "moved", "late"]) {
                    fresh.classList.toggle(name, current.classList.contains(name));
                }
                for (const name of ["--dx", "--dy"]) {
                    fresh.style.setProperty(name, current.style.getPropertyValue(name));
                }
            }
            for (const name of current.getAttributeNames()) {
                if (name === "open" && current.localName === "details") continue;
                if (!fresh.hasAttribute(name)) current.removeAttribute(name);
            }
            for (const attr of fresh.attributes) {
                if (current.getAttribute(attr.name) !== attr.value) current.setAttribute(attr.name, attr.value);
            }
            patchChildren(current, fresh);
        }
        for (const remaining of siblings.values()) {
            for (const child of remaining) child.remove();
        }
    }

    function updateAges() {
        const now = Date.now();
        for (const stamp of document.querySelectorAll("time[datetime]")) {
            const seconds = Math.max(0, Math.floor((now - Date.parse(stamp.dateTime)) / 1000));
            if (!Number.isFinite(seconds)) continue;
            const minutes = Math.floor(seconds / 60);
            const hours = Math.floor(minutes / 60);
            const pad = value => String(value).padStart(2, "0");
            const age = seconds < 60 ? seconds + "s" : minutes < 60 ? minutes + "m" :
                hours < 24 ? hours + "h" + pad(minutes % 60) + "m" : Math.floor(hours / 24) + "d" + pad(hours % 24) + "h";
            if (stamp.textContent !== age + " ago") stamp.textContent = age + " ago";
        }
    }

    // The server writes every clock in UTC (HH:MM, HH:MM:SS, MM-DD HH:MM, all ending in Z) in text,
    // pills and chart tooltips alike, and leaves the date out on the current UTC day; the page
    // rewrites those in the picked zone. Each text node keeps its UTC source, so the zone can change
    // again, and a node the refresh rewrote is converted from its new text.
    const picker = document.querySelector(".tz");
    const zoneControl = picker?.closest(".zone");
    const zoneKey = "harness.dashboard.zone";
    const localZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    // Browsers that cannot list zones offer only Local and UTC.
    const zones = typeof Intl.supportedValuesOf === "function" ? Intl.supportedValuesOf("timeZone") : [];
    const sources = new WeakMap();
    // The first group stands in for a lookbehind, which older Safari cannot parse: a clock starts
    // the text or follows a character that is not a word character, colon or hyphen.
    const utcClock = /(^|[^\w:-])(?:(\d\d)-(\d\d) )?(\d\d):(\d\d)(?::(\d\d))?Z(?!\w)/g;

    function zone() {
        const saved = stored.get(zoneKey);
        return saved && (saved === "UTC" || zones.includes(saved)) ? saved : localZone;
    }

    function inZone(date, timeZone, seconds) {
        const parts = Object.fromEntries(new Intl.DateTimeFormat("en-CA", {timeZone, hourCycle: "h23",
            month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit",
            second: seconds ? "2-digit" : undefined}).formatToParts(date).map(part => [part.type, part.value]));
        const today = new Intl.DateTimeFormat("en-CA", {timeZone, month: "2-digit", day: "2-digit"})
            .format(new Date()) === `${parts.month}-${parts.day}`;
        const clock = `${parts.hour}:${parts.minute}` + (seconds ? `:${parts.second}` : "") +
            (timeZone === "UTC" ? "Z" : "");
        return today ? clock : `${parts.month}-${parts.day} ${clock}`;
    }

    function convertClocks() {
        const timeZone = zone();
        const now = new Date();
        const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
        for (let node = walker.nextNode(); node; node = walker.nextNode()) {
            if (node.parentElement?.closest("time[datetime],script,style,select")) continue;
            const known = sources.get(node);
            const source = known && known.shown === node.data ? known.source : node.data;
            if (!known && !utcClock.test(source)) continue;
            utcClock.lastIndex = 0;
            const shown = source.replace(utcClock, (_, before, month, day, hour, minute, second) => {
                const date = new Date(Date.UTC(now.getUTCFullYear(), month ? month - 1 : now.getUTCMonth(),
                    day ? Number(day) : now.getUTCDate(), Number(hour), Number(minute), Number(second || 0)));
                // The server prints no year. Its clocks are past events and resets at most weeks
                // ahead, so the month-day is the latest of last, this or next year's that lies no
                // more than 31 days ahead of now: a weekly reset and a clock across New Year hold.
                if (month) {
                    const year = date.getUTCFullYear();
                    const latest = [year + 1, year, year - 1]
                        .map(candidate => new Date(date.getTime()).setUTCFullYear(candidate))
                        .find(time => time - now <= 31 * 86400000);
                    date.setTime(latest);
                }
                return before + inZone(date, timeZone, second !== undefined);
            });
            sources.set(node, {source, shown});
            if (node.data !== shown) node.data = shown;
        }
    }

    // The zone as its clocks are labelled where it is, such as PST or GMT+9.
    function shortName(timeZone) {
        return new Intl.DateTimeFormat("en-US", {timeZone, timeZoneName: "short"}).formatToParts(new Date())
            .find(part => part.type === "timeZoneName")?.value ?? timeZone;
    }

    function fillPicker() {
        if (!picker) return;
        const option = (value, label) => new Option(label, value);
        picker.append(option(localZone, `Local (${localZone.replaceAll("_", " ")})`), option("UTC", "UTC"));
        if (zones.length) {
            const others = document.createElement("optgroup");
            others.label = "All zones";
            others.append(...zones.map(name => option(name, name.replaceAll("_", " "))));
            picker.append(others);
        }
        const name = () => {
            zoneControl.title = `Time zone: ${picker.selectedOptions[0]?.label ?? picker.value}`;
            zoneControl.querySelector(".zone-name").textContent = shortName(picker.value);
        };
        picker.value = zone();
        name();
        zoneControl.hidden = false;
        picker.addEventListener("change", () => {
            stored.set(zoneKey, picker.value === localZone ? "" : picker.value);
            name();
            convertClocks();
        });
    }

    // Past two warnings and errors side by side, they fold into their count in the worst one's colour.
    // Patching puts the server's plain pills back, so this reruns after every patch and reopens the
    // groups a click left open, known by where they sit in their section.
    const alertPill = ".pill.warning,.pill.serious,.pill.critical";
    const pinnedAlerts = new Set();

    function alertKey(parent) {
        const slot = parent.closest("[data-section]");
        const path = [];
        for (let node = parent; node && node !== slot; node = node.parentElement) {
            path.push(Array.prototype.indexOf.call(node.parentElement.children, node));
        }
        return (slot?.dataset.section ?? "") + ":" + path.reverse().join(".");
    }

    function setAlertsOpen(group, open) {
        group.classList.toggle("open", open);
        group.querySelector(":scope > button").setAttribute("aria-expanded", String(open));
        if (open) pinnedAlerts.add(group.dataset.key);
        else pinnedAlerts.delete(group.dataset.key);
    }

    function foldAlerts() {
        const parents = new Set();
        for (const pill of document.querySelectorAll("main :is(" + alertPill + ")")) {
            if (!pill.closest(".fold")) parents.add(pill.parentElement);
        }
        for (const parent of parents) {
            const pills = [...parent.children].filter(child => child.matches(alertPill));
            if (pills.length <= 2) continue;
            const worst = ["critical", "serious", "warning"].find(level => pills.some(pill => pill.classList.contains(level)));
            const group = document.createElement("span");
            group.className = "fold";
            group.dataset.key = alertKey(parent);
            const count = document.createElement("button");
            count.type = "button";
            count.className = "pill " + worst;
            count.setAttribute("aria-label", pills.length + " warnings and errors");
            count.append(document.createElement("i"), String(pills.length));
            const list = document.createElement("span");
            list.className = "fold-list";
            parent.insertBefore(group, pills[0]);
            list.append(...pills);
            group.append(count, list);
            setAlertsOpen(group, pinnedAlerts.has(group.dataset.key));
        }
    }

    document.addEventListener("click", event => {
        const group = event.target.closest(".fold");
        for (const open of document.querySelectorAll(".fold.open")) {
            if (open !== group) setAlertsOpen(open, false);
        }
        if (event.target.closest(".fold > button")) setAlertsOpen(group, !group.classList.contains("open"));
    });
    // Escape closes every open list, and focus inside one goes back to its count.
    document.addEventListener("keydown", event => {
        if (event.key !== "Escape") return;
        for (const open of document.querySelectorAll(".fold.open")) {
            setAlertsOpen(open, false);
            if (open.contains(document.activeElement)) open.querySelector(":scope > button").focus();
        }
    });

    // Over several projects, a row of their names narrows the Queue view to one. The choice is kept
    // per browser and applied by one style rule, which the view's patches leave alone.
    const projectKey = "harness.dashboard.project";
    const projectRule = document.head.appendChild(document.createElement("style"));

    function showProject(name) {
        projectRule.textContent = name
            ? `#queue [data-project]:not([data-project="${CSS.escape(name)}"]){display:none}` : "";
        for (const button of document.querySelectorAll(".filter button")) {
            button.setAttribute("aria-pressed", String(button.value === name));
        }
    }

    function fillFilter() {
        const filter = document.querySelector(".filter");
        const names = [...new Set([...document.querySelectorAll("#queue [data-project]")]
            .map(row => row.dataset.project).filter(Boolean))].sort();
        if (!filter || names.length < 2) {
            if (filter) filter.hidden = true;
            showProject("");
            return;
        }
        const choices = ["", ...names];
        if ([...filter.children].map(button => button.value).join("\n") !== choices.join("\n")) {
            filter.replaceChildren(...choices.map(name => {
                const button = document.createElement("button");
                button.type = "button";
                button.value = name;
                button.textContent = name || "All";
                return button;
            }));
        }
        filter.hidden = false;
        const kept = stored.get(projectKey) || "";
        showProject(names.includes(kept) ? kept : "");
    }

    document.addEventListener("click", event => {
        const button = event.target.closest?.(".filter button");
        if (!button) return;
        stored.set(projectKey, button.value);
        showProject(button.value);
    });

    // The sidebar stays open beside the content until its pin collapses it; the choice is kept per
    // browser.
    const pin = document.querySelector(".pin");
    const pinKey = "harness.dashboard.sidebar";

    function setPinned(pinned) {
        document.documentElement.classList.toggle("collapsed", !pinned);
        pin.setAttribute("aria-pressed", String(pinned));
    }

    function fillPin() {
        if (!pin) return;
        setPinned(stored.get(pinKey) !== "collapsed");
        pin.hidden = false;
        pin.addEventListener("click", () => {
            const pinned = document.documentElement.classList.contains("collapsed");
            stored.set(pinKey, pinned ? "" : "collapsed");
            setPinned(pinned);
        });
    }

    // A scroll area takes the keyboard only while it overflows; a tab stop on one that cannot
    // scroll would be an empty stop. Patching restores the markup's attributes, so this reruns.
    function markScrollers() {
        for (const area of document.querySelectorAll(".scroll,.hscroll,.flow-scroll")) {
            const overflows = area.scrollHeight > area.clientHeight || area.scrollWidth > area.clientWidth;
            if (overflows) area.tabIndex = 0;
            else area.removeAttribute("tabindex");
        }
    }

    // On a narrow screen the views' links scroll sideways in a strip; a side with more links past it
    // fades, so the strip reads as one that scrolls. Patching restores the markup's classes, so this
    // reruns.
    function markNavEnds() {
        const strip = document.querySelector(".side ul");
        if (!strip) return;
        const past = strip.scrollWidth - strip.clientWidth;
        strip.classList.toggle("more-start", strip.scrollLeft > 1);
        strip.classList.toggle("more-end", strip.scrollLeft < past - 1);
    }

    // One view shows at a time; the markup stacks them all, so the page reads whole without this
    // script. A link into a view shows that view, and any other anchor (the skip link) keeps it.
    function listed(view) {
        return document.querySelector(`.side a[href="#${CSS.escape(view.id)}"]`);
    }

    function showView(moveFocus) {
        let name = "";
        try {
            name = decodeURIComponent(location.hash.slice(1));
        } catch {
            // A malformed hash names nothing: the overview shows.
        }
        const target = name ? document.getElementById(name) : null;
        let view = target?.closest("main > .view");
        if (!view && target && current?.isConnected) view = current;
        if (!view || !listed(view)) view = document.getElementById("overview");
        if (!view) return;
        for (const other of document.querySelectorAll("main > .view")) {
            other.classList.toggle("current", other === view);
        }
        for (const link of document.querySelectorAll(".side a")) {
            if (link === listed(view)) link.setAttribute("aria-current", "page");
            else link.removeAttribute("aria-current");
        }
        if (view !== current) listed(view).scrollIntoView({block: "nearest", inline: "nearest"});
        if (moveFocus && view !== current) {
            scrollTo(0, 0);
            (target && target !== view && view.contains(target) ? target : view).focus({preventScroll: true});
        }
        current = view;
    }

    async function poll() {
        clearTimeout(timer);
        if (polling || document.hidden) return;
        polling = true;
        try {
            const response = await fetch(url("/api/sections"), {cache: "no-store",
                headers: validator ? {"If-None-Match": validator} : {}});
            if (response.status === 304) return;
            if (!response.ok) throw Error("Section index: " + response.status);
            const versions = await response.json();
            // A panel whose source came up after the page loaded has no place in it yet.
            if (Object.keys(versions).some(name => !sections.has(name) && !name.startsWith("machine-"))) {
                location.reload();
                return;
            }
            const changed = Object.entries(versions).filter(([name, hash]) => sections.get(name)?.dataset.version !== hash);
            const updates = await Promise.all(changed.map(async ([name, hash]) => {
                const fragment = await fetch(url("/api/sections/" + hash));
                if (!fragment.ok) throw Error("Section " + name + ": " + fragment.status);
                const template = document.createElement("template");
                template.innerHTML = await fragment.text();
                return [name, hash, template.content];
            }));
            const machines = document.querySelector(".machines");
            for (const [name, hash, content] of updates) {
                let slot = sections.get(name);
                if (!slot) {
                    slot = document.createElement("div");
                    slot.dataset.section = name;
                    sections.set(name, slot);
                }
                patchChildren(slot, content);
                slot.dataset.version = hash;
            }
            for (const [name, slot] of sections) {
                if (!Object.hasOwn(versions, name)) {
                    slot.remove();
                    sections.delete(name);
                }
            }
            let cursor = machines.firstElementChild;
            for (const name of Object.keys(versions).filter(name => name.startsWith("machine-"))) {
                const slot = sections.get(name);
                if (slot !== cursor) machines.insertBefore(slot, cursor);
                cursor = slot.nextElementSibling;
            }
            validator = response.headers.get("ETag");
        } catch (error) {
            console.warn("Dashboard update deferred", error.message);
        } finally {
            polling = false;
            if (!document.hidden) timer = setTimeout(poll, interval);
            runEach(() => showView(false), markScrollers, markNavEnds, convertClocks, foldAlerts, fillFilter);
            if (!document.hidden) runEach(updateAges);
        }
    }

    document.addEventListener("visibilitychange", () => {
        clearTimeout(timer);
        if (!document.hidden) poll();
    });
    addEventListener("resize", () => runEach(markScrollers, markNavEnds));
    // Scrolling does not bubble; the capture phase sees the strip's.
    document.addEventListener("scroll", event => {
        if (event.target.matches?.(".side ul")) markNavEnds();
    }, {capture: true, passive: true});
    addEventListener("hashchange", () => showView(true));
    document.documentElement.classList.add("views");
    if (!document.hidden) timer = setTimeout(poll, interval);
    runEach(() => showView(false), markScrollers, markNavEnds, updateAges, fillPicker, fillPin, convertClocks,
        foldAlerts, fillFilter);
    // Every view starts where the masthead ends, so one opened by its own link shows from the page's
    // top, masthead and all, rather than where the browser scrolled its anchor to.
    if (current && location.hash === "#" + current.id) scrollTo(0, 0);
})();
