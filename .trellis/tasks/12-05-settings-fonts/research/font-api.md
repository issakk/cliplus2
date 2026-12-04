# Pinned CPUI font APIs

Revision: f4a1586cfb76d04543f7b0e1c56543852edfc572.
Read-only checkout: C:/Users/issak/.cargo/git/checkouts/cpui-40a5fc79a1e6445b/f4a1586.

- `Theme::with_font_size` sets base logical sizes and preserves text scale. `Ui::set_theme`
  changes shared application themes; the runner syncs style between windows.
- The runner owns the startup `FontSet` (`app/runner.rs` lines 50–110); later renderers
  clone the first renderer's font system (around lines 190–210). No public Ui font-set
  setter exists at this revision. Renderer::set_fonts requires mutable renderer access,
  which Ui does not expose. Do not simulate runtime weight mutation or upgrade CPUI.
- `Options::fonts(FontSet)` and public `options.fonts` carry font setup before startup.
- `FontWeights::uniform(FontWeight(u16))` sets native UI/mono weights. Values are clamped
  by CPUI to 100–900. Native text styling adds offsets relative to the family's base.
- `FontSet::add(FontStack::proportional(fonts.ui.clone()).weight(FontWeight::NORMAL))`
  returns a FontKind with an independent 400 baseline. Keep the returned kind rather
  than inventing a custom-font index. This makes `.font_weight(FontWeight(draft_weight))`
  in the preview accurate even after restarting with a non-400 global UI weight.
- Native text supports `.font(FontKind)` and `.font_weight(FontWeight)`.
- `Ui::with_theme(current.with_font_size(draft_size), ..)` previews exact body size with
  accessibility scale; `.text_size(draft_size)` alone treats sizes above current body
  size as headings and can scale the preview differently from the saved body font.
- Native `ui.slider` and `ui.number_input` accept any integer/f32/f64 (`Num`), so both
  draft settings can remain integers. `.step` affects slider increments/steppers.
- Native tabs plus `ui.key(page,..)` keep per-page field IDs from reusing another
  page's input cursor. Release hotkey suspension when its field/page disappears.
- Native card default padding is 2*spacing. Popup height arithmetic must use the exact
  padding actually specified; do not remove an explicit override without fixing metrics.
