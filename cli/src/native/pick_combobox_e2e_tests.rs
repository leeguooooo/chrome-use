//! `pick` on react-select style comboboxes (hand-written fixture, no React).
use super::*;

/// A small stand-in for react-select's DOM and behaviour: a control that opens
/// on a trusted mousedown, a read-only 1px "dummy" input shifted 100px left when
/// the select is not searchable, a placeholder / singleValue sibling, hashed
/// `css-*` class names, a portal-less menu, ArrowDown/Enter keyboard
/// navigation with aria-activedescendant, and a hidden form input. Synthetic
/// events are ignored, as a page that checks isTrusted would.
const REACT_SELECT_FIXTURE: &str = r##"<!doctype html><meta charset="utf-8"><style>
body{margin:0;font:14px sans-serif} .row{display:flex;align-items:center;margin:24px 0;position:relative}
.label{width:160px} .slot{width:260px;position:relative}
.ctl{display:flex;min-height:38px;border:1px solid #ccc;border-radius:4px;background:#fff;cursor:default}
.vc{display:grid;flex:1;padding:2px 8px;align-items:center}
.ph,.sv{grid-area:1/1/2/3;color:#888} .sv{color:#222}
.ig{grid-area:1/1/2/3;display:inline-grid}
.ind{width:36px;display:flex;align-items:center;justify-content:center}
.menu{position:absolute;top:100%;left:0;right:0;z-index:3;background:#fff;border:1px solid #ccc;margin-top:4px}
.opt{padding:8px 12px} .opt.f{background:#deebff}
.cover{position:absolute;left:0;top:-10px;width:460px;height:260px;z-index:9}
</style>
<form id="f">
<div class="row"><div class="label">Year</div><div class="slot" id="year"></div></div>
<div style="height:160px"></div>
<div class="row"><div class="cover" title="help layer"></div><div class="label">Fruit</div><div class="slot" id="fruit"></div></div>
<div style="height:220px"></div>
<div class="row"><div class="label">City</div><div class="slot" id="city"></div></div>
</form>
<script>
window.trace = [];
function mount(slot, n, name, options, { searchable = false, roleOption = true, value = -1, apple = false } = {}) {
  const s = { open: false, focused: -1, value, filter: '' };
  const input = document.createElement('input');
  input.id = 'react-select-' + n + '-input';
  input.setAttribute('role', 'combobox');
  input.setAttribute('aria-autocomplete', 'list');
  input.setAttribute('aria-haspopup', 'true');
  input.setAttribute('aria-expanded', 'false');
  input.autocomplete = 'off';
  if (searchable) {
    input.style.cssText = 'color:inherit;background:0;opacity:1;width:100%;grid-area:1/2;font:inherit;min-width:2px;border:0;margin:0;outline:0;padding:0';
  } else {
    // Like react-select 5: not readOnly, only marked read-only for AT.
    input.setAttribute('aria-readonly', 'true');
    input.setAttribute('inputmode', 'none');
    input.style.cssText = 'background:0;border:0;caret-color:transparent;font-size:inherit;grid-area:1/1/2/3;outline:0;padding:0;width:1px;color:transparent;left:-100px;opacity:0;position:relative;transform:scale(.01)';
  }
  const hidden = document.createElement('input');
  hidden.type = 'hidden'; hidden.name = name;
  const ctl = document.createElement('div');
  ctl.className = 'css-13cymwt-control ctl';
  const vc = document.createElement('div');
  vc.className = 'css-hlgwow-ValueContainer vc';
  const shown = document.createElement('div');
  const ig = document.createElement('div');
  ig.className = 'css-19bb58m ig';
  ig.appendChild(input);
  vc.append(shown, ig);
  const ind = document.createElement('div');
  ind.className = 'css-1xc3v61-indicatorContainer ind';
  ind.setAttribute('aria-hidden', 'true');
  ind.textContent = 'v';
  ctl.append(vc, ind);
  slot.className = 'css-b62m3t-container slot';
  slot.append(ctl, hidden);
  let menu = null;
  const visible = () => options.map((t, i) => [t, i]).filter(([t]) => !s.filter || t.toLowerCase().includes(s.filter.toLowerCase()));
  const render = () => {
    shown.className = s.value >= 0 ? 'css-1dimb5e-singleValue sv' : 'css-1jqq78o-placeholder ph';
    shown.textContent = s.value >= 0 ? options[s.value] : 'Select...';
    shown.style.visibility = s.filter ? 'hidden' : '';
    hidden.value = s.value >= 0 ? options[s.value].replace(/年$/, '') : '';
    input.setAttribute('aria-expanded', String(s.open));
    if (menu) { menu.remove(); menu = null; }
    input.removeAttribute('aria-controls');
    input.removeAttribute('aria-activedescendant');
    if (!s.open) return;
    menu = document.createElement('div');
    menu.className = 'css-1nmdiq5-menu menu';
    const list = document.createElement('div');
    list.className = 'css-1n6sfyv-MenuList';
    if (roleOption) { list.setAttribute('role', 'listbox'); list.id = 'react-select-' + n + '-listbox'; input.setAttribute('aria-controls', list.id); }
    for (const [t, i] of visible()) {
      const o = document.createElement('div');
      o.className = (i === s.focused ? 'css-d7l1ni-option opt f' : 'css-10wo9uf-option opt');
      o.id = 'react-select-' + n + '-option-' + i;
      o.tabIndex = -1;
      if (roleOption) { o.setAttribute('role', 'option'); o.setAttribute('aria-selected', String(i === s.value)); }
      o.textContent = t;
      o.addEventListener('mousedown', e => e.preventDefault());
      o.addEventListener('click', e => { if (!e.isTrusted) return; trace.push(name + ':click'); choose(i); });
      list.appendChild(o);
    }
    // On Apple devices react-select sets no aria-activedescendant and names
    // the highlighted option in a live region instead.
    if (s.focused >= 0 && !apple) input.setAttribute('aria-activedescendant', 'react-select-' + n + '-option-' + s.focused);
    if (s.focused >= 0 && apple) {
      const v = visible().map(([, i]) => i);
      const live = document.createElement('span');
      live.id = 'aria-focused';
      live.style.cssText = 'position:absolute;width:1px;height:1px;overflow:hidden;clip:rect(0 0 0 0)';
      live.textContent = options[s.focused] + (s.focused === s.value ? ' selected' : '') + ', ' + (v.indexOf(s.focused) + 1) + ' of ' + v.length + '.';
      menu.appendChild(live);
    }
    menu.appendChild(list);
    slot.appendChild(menu);
  };
  const choose = i => { s.value = i; s.open = false; s.filter = ''; input.value = ''; s.focused = -1; render(); };
  const open = () => { s.open = true; const v = visible().map(([, i]) => i); s.focused = v.includes(s.value) ? s.value : (v[0] ?? -1); render(); };
  ctl.addEventListener('mousedown', e => {
    if (!e.isTrusted) return;
    trace.push(name + ':mousedown');
    if (e.target !== input) e.preventDefault();
    input.focus();
    if (s.open) { s.open = false; render(); } else open();
  });
  input.addEventListener('keydown', e => {
    if (!e.isTrusted) return;
    const v = visible().map(([, i]) => i);
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      trace.push(name + ':' + e.key);
      if (!s.open) { open(); return; }
      const at = v.indexOf(s.focused);
      s.focused = v[Math.max(0, Math.min(v.length - 1, at + (e.key === 'ArrowDown' ? 1 : -1)))];
      render();
    } else if (e.key === 'Enter' && s.open && s.focused >= 0) {
      e.preventDefault(); trace.push(name + ':Enter'); choose(s.focused);
    } else if (e.key === 'Escape') { s.open = false; render(); }
  });
  input.addEventListener('input', e => { if (!searchable) return; s.filter = input.value; open(); });
  input.addEventListener('blur', () => { s.open = false; s.filter = ''; input.value = ''; render(); });
  render();
}
mount(document.getElementById('year'), 2, 'year', ['2024年', '2025年', '2026年']);
mount(document.getElementById('fruit'), 3, 'fruit', ['Apple', 'Banana', 'Cherry', 'Durian'], { roleOption: false, value: 2, apple: true });
mount(document.getElementById('city'), 4, 'city', ['Aomori', 'Kyoto', 'Nagoya', 'Osaka', 'Sapporo'], { searchable: true });
</script>"##;

async fn value_of(state: &mut DaemonState, name: &str) -> Value {
    eval_in(
        state,
        &format!("document.querySelector('[name={name}]').value"),
    )
    .await
}

/// A non-searchable react-select whose dummy input sits under its label, a
/// covered one that only the keyboard can reach (with a value already chosen),
/// and a searchable one. Each pick must commit the option and read it back.
#[tokio::test]
#[ignore]
async fn e2e_pick_react_select_style_comboboxes() {
    let (port, server) = spawn_html_server(REACT_SELECT_FIXTURE.to_string()).await;
    let mut state = DaemonState::new();
    launch_on(port, &mut state).await;

    // "2026" names the option "2026年" by prefix. The input itself is covered
    // by the label, so the control is what gets clicked.
    let year = run_cmd(
        &mut state,
        json!({"id":"year","action":"pick","selector":"#react-select-2-input","option":"2026"}),
    )
    .await;
    assert_success(&year);
    assert_eq!(get_data(&year)["picked"], "2026年", "{year}");
    assert_eq!(get_data(&year)["verified"], true, "{year}");
    assert_eq!(get_data(&year)["value"], "2026年", "{year}");
    assert_eq!(value_of(&mut state, "year").await, json!("2026"));

    // Everything around this one is covered by a layer, so no pointer reaches
    // the control or its menu: the keyboard opens it and walks from the
    // current value (Cherry) up to Banana, reading where it is from the live
    // region (react-select on macOS sets no aria-activedescendant).
    let fruit = run_cmd(
        &mut state,
        json!({"id":"fruit","action":"pick","selector":"#react-select-3-input","option":"banana"}),
    )
    .await;
    assert_success(&fruit);
    assert_eq!(get_data(&fruit)["picked"], "Banana", "{fruit}");
    assert_eq!(get_data(&fruit)["dispatch"], "keyboard", "{fruit}");
    assert_eq!(get_data(&fruit)["verified"], true, "{fruit}");
    assert_eq!(value_of(&mut state, "fruit").await, json!("Banana"));

    // Searchable: typing filters the list, the option is clicked, and the
    // cleared search input is not mistaken for a failed choice.
    let city = run_cmd(
        &mut state,
        json!({"id":"city","action":"pick","selector":"#react-select-4-input","option":"Osaka"}),
    )
    .await;
    assert_success(&city);
    assert_eq!(get_data(&city)["picked"], "Osaka", "{city}");
    assert_eq!(get_data(&city)["verified"], true, "{city}");
    assert_eq!(value_of(&mut state, "city").await, json!("Osaka"));

    // An option that does not exist is an error that lists what does, and does
    // not suggest typing into a read-only field.
    let missing = run_cmd(
        &mut state,
        json!({"id":"missing","action":"pick","selector":"#react-select-2-input","option":"1999"}),
    )
    .await;
    assert_eq!(missing["success"], false, "{missing}");
    let error = missing["error"].as_str().unwrap_or_default();
    assert!(error.contains("2024年"), "{error}");
    assert!(!error.contains("`type"), "{error}");
    assert_eq!(value_of(&mut state, "year").await, json!("2026"));

    // `select` with one value on the custom control runs `pick`.
    let select = run_cmd(
        &mut state,
        json!({"id":"select","action":"select","selector":"#react-select-2-input","values":["2025"]}),
    )
    .await;
    assert_success(&select);
    assert_eq!(get_data(&select)["engine"], "pick", "{select}");
    assert_eq!(get_data(&select)["verified"], true, "{select}");
    assert_eq!(value_of(&mut state, "year").await, json!("2025"));

    close_state(&mut state).await;
    server.abort();
}

/// Minimal versions of the portal structures in #985 and #987. Only real
/// pointer events commit the label, and a second open closes the menu.
#[tokio::test]
#[ignore]
async fn e2e_pick_vue_portals_and_snapshot_options() {
    let html = r##"<!doctype html><style>
      .el-select__wrapper,.ant-select-selector {display:block;width:240px;height:40px;border:1px solid}
      input {width:1px;opacity:0;pointer-events:none}
      li,.ant-select-item-option {padding:10px;cursor:pointer}
    </style>
    <div role="dialog"><div class="el-select"><div id="wrap" class="el-select__wrapper">
      <input id="el" role="combobox" aria-controls="choices" aria-expanded="false" readonly>
      <span class="el-select__placeholder">Red</span></div></div></div>
    <div class="ant-select"><div id="antwrap" class="ant-select-selector">
      <input id="ant" role="combobox" aria-controls="codes" aria-expanded="false" readonly>
      <span class="ant-select-selection-item">Choose</span></div></div>
    <div aria-hidden="true"><ul id="choices" class="el-select-dropdown" hidden>
      <li class="el-select-dropdown__item" role="option">Blue</li></ul></div>
    <div id="menu" class="ant-select-dropdown" hidden>
      <div role="listbox" id="codes" style="height:0;overflow:hidden"><div role="option">M</div></div>
      <div class="ant-select-item-option">Male</div></div>
    <script>
    function bind(id, menu, option) {
      const input=document.getElementById(id), wrap=input.parentElement;
      const popup=document.getElementById(menu);
      const toggle=()=>{popup.hidden=!popup.hidden;input.setAttribute('aria-expanded',String(!popup.hidden))};
      wrap.onclick=e=>{if(e.isTrusted)toggle()};
      popup.querySelector(option).onclick=e=>{if(e.isTrusted){wrap.querySelector('span').textContent=e.currentTarget.textContent;toggle()}};
    }
    bind('el','choices','li');bind('ant','menu','.ant-select-item-option');
    </script>"##;
    let (port, server) = spawn_html_server(html.to_string()).await;
    let mut state = DaemonState::new();
    launch_on(port, &mut state).await;
    for (selector, option) in [("#ant", "Male"), ("#el", "Blue")] {
        let answer = run_cmd(
            &mut state,
            json!({"id":"p","action":"pick","selector":selector,"option":option}),
        )
        .await;
        assert_success(&answer);
        assert_eq!(answer["data"]["verified"], true, "{answer}");
    }
    // A search input returns no suggestions until typing. Its typed text
    // alone must not be mistaken for the committed selection.
    eval_in(
        &mut state,
        r#"(() => {
        const el=document.querySelector('#ant');
        el.readOnly=false;
        el.style.cssText='width:100px;opacity:1;pointer-events:auto';
        const item=document.querySelector('.ant-select-item-option');
        item.hidden=true;
        el.oninput=()=>{item.textContent='Tourist';item.hidden=false};
    })()"#,
    )
    .await;
    let search = run_cmd(
        &mut state,
        json!({"id":"q","action":"pick","selector":"#ant","option":"Tourist"}),
    )
    .await;
    assert_success(&search);
    assert_eq!(search["data"]["verified"], true, "{search}");
    assert_eq!(search["data"]["via"], "typed", "{search}");
    assert_success(
        &run_cmd(
            &mut state,
            json!({"id":"c","action":"click","selector":"#wrap"}),
        )
        .await,
    );
    let snap = run_cmd(
        &mut state,
        json!({"id":"s","action":"snapshot","interactive":true}),
    )
    .await;
    let text = snap["data"]["snapshot"].as_str().unwrap();
    let row = text
        .lines()
        .find(|l| l.contains("option \"Blue\""))
        .expect(text);
    let key = row.split("ref=").nth(1).unwrap().split(']').next().unwrap();
    assert_success(
        &run_cmd(
            &mut state,
            json!({"id":"r","action":"click","selector":format!("@{key}")}),
        )
        .await,
    );
    assert_eq!(
        eval_in(&mut state, "document.getElementById('choices').hidden").await,
        true
    );
    close_state(&mut state).await;
    server.abort();
}
