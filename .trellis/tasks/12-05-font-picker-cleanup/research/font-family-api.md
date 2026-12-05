# CPUI font family API

Revision f4a1586cfb76d04543f7b0e1c56543852edfc572 (read-only checkout).

- Installed families: `cpui_render::installed_fonts() -> &'static [FontFamily]`, with
  `family.name` usable as `FontSpec::Name` and `family.monospaced`. The first call reads
  font files and can be slow, so fill the menu on a background thread; the list is cached
  process-wide (newly installed fonts appear after restart).
- `cpui` re-exports native renderer types (`FontSet`, `FontStack`, `FontKind`, `FontWeight`,
  `FontWeights`, `FontSystem`, `GenericFamily`) but not arbitrary CPUI-render helpers. If
  `installed_fonts` is not re-exported through `cpui`, add `cpui-render` as the same pinned
  git/rev dependency as `cpui`; do not add an unrelated font library.
- `FontSet.ui` is an ordered fallback chain. Put the chosen family first, keep Microsoft
  YaHei UI / Microsoft YaHei / system UI after it. `FontSet::add(FontStack::proportional(..)
  .weight(FontWeight::NORMAL))` gives an independent preview `FontKind`.
- `FontSet.weights = FontWeights::uniform(FontWeight(w))` is the global UI/mono weight.
  Weight is applied relative to a font stack's baseline; the preview stack pins 400 so a
  draft weight is not offset by a saved non-400 global weight.
- `Options::fonts(FontSet)` is consumed by the CPUI runner once at startup and is shared by
  all windows. `Renderer::set_fonts` / `FontSystem::new` need mutable renderer access that
  the public `Ui` does not expose. Therefore family/weight changes require restart; only
  `ui.set_theme(...with_font_size(..))` is live.
- `Ui::combobox(&mut String, &[(String, String)])` is searchable for long lists; options get
  filtered by typed text (including Han), and selection reports `.changed()`.
- `FontSession` availability: the picker is optional state; never fail app startup if it
  cannot load. Show the native fallback label instead.
