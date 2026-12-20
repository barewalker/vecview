// Source of the README demo screenshot (docs/images/demo.png).
#set page(width: 160mm, height: 200mm, margin: 14mm)
#set text(font: ("Libertinus Serif", "Noto Serif CJK JP"), size: 10.5pt)
#set heading(numbering: "1.")
#set math.equation(numbering: "(1)")
#show heading: set text(font: ("Libertinus Serif", "Noto Sans CJK JP"))

#align(center)[
  #text(17pt, weight: "bold")[Damped oscillation of a spring]
  #v(-4pt)
  #text(11pt)[ばね振り子の減衰振動]
]

= Model
A mass $m$ on a spring of stiffness $k$ with viscous damping $c$ obeys
$ m dot.double(x) + c dot(x) + k x = 0, $ <eq-motion>
whose underdamped solution is
$ x(t) = A e^(-zeta omega_0 t) cos(omega_d t + phi),
  quad omega_d = omega_0 sqrt(1 - zeta^2). $ <eq-sol>

= Response
#figure(
  {
    let w = 360pt
    let h = 120pt
    let pts = range(0, 241).map(i => {
      let t = i / 240 * 6 * calc.pi
      let y = calc.exp(-0.12 * t) * calc.cos(t)
      (t / (6 * calc.pi) * w, h / 2 - y * h / 2.2)
    })
    let env(s) = range(0, 241).map(i => {
      let t = i / 240 * 6 * calc.pi
      (t / (6 * calc.pi) * w, h / 2 - s * calc.exp(-0.12 * t) * h / 2.2)
    })
    let poly(ps, stroke) = curve(stroke: stroke, curve.move(ps.first()), ..ps.slice(1).map(p => curve.line(p)))
    box(width: w, height: h, {
      place(line(start: (0pt, h / 2), end: (w, h / 2), stroke: 0.4pt + gray))
      place(poly(env(1), (paint: gray, dash: "dashed", thickness: 0.6pt)))
      place(poly(env(-1), (paint: gray, dash: "dashed", thickness: 0.6pt)))
      place(poly(pts, 1.2pt + rgb("#1f6fb5")))
    })
  },
  caption: [Displacement $x(t)$ for $zeta = 0.12$; dashed lines show the envelope.],
) <fig-resp>

@fig-resp shows the decay predicted by @eq-sol. The amplitude falls by
the factor $e^(-2 pi zeta \/ sqrt(1 - zeta^2))$ each cycle.

#figure(
  table(
    columns: 3,
    stroke: none,
    align: (left, center, center),
    table.hline(stroke: 0.8pt),
    table.header[Damping ratio $zeta$][Cycles to 10%][Regime],
    table.hline(stroke: 0.4pt),
    [0.05], [7.3], [underdamped],
    [0.12], [3.0], [underdamped],
    [1.00], [—], [critical],
    table.hline(stroke: 0.8pt),
  ),
  caption: [Decay for several damping ratios.],
)
