use gpui_kit::*;

/// Coordinates use the original overview's 320 × 112 drawing space.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diagram {
    pub description: String,
    pub x_label: String,
    pub y_label: String,
    pub paths: Vec<Vec<(f64, f64)>>,
    pub references: Vec<Vec<(f64, f64)>>,
    pub areas: Vec<[f64; 4]>,
    pub markers: Vec<(f64, f64)>,
    pub dimmed: bool,
}
impl Diagram {
    pub fn new(description: String, x_label: String, y_label: String) -> Self {
        Self {
            description,
            x_label,
            y_label,
            ..Self::default()
        }
    }
}

pub fn render(graph: Diagram, cx: &App) -> Div {
    let p = super::super::theme::palette(cx);
    let curve_color = if graph.dimmed { p.muted } else { p.accent };
    let area_color = if graph.dimmed {
        p.muted.opacity(0.14)
    } else {
        p.accent.opacity(0.18)
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .text_color(p.plot_label)
        .child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(div().text_size(px(12.)).child(graph.description.clone()))
                .child(div().text_size(px(11.)).child(graph.y_label.clone())),
        )
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let position = |(x, y): (f64, f64)| {
                        point(
                            bounds.left() + bounds.size.width * (x as f32 / 320.),
                            bounds.top() + bounds.size.height * (y as f32 / 112.),
                        )
                    };
                    let grid = [
                        vec![(36., 33.), (308., 33.)],
                        vec![(36., 54.), (308., 54.)],
                        vec![(104., 12.), (104., 86.)],
                        vec![(172., 12.), (172., 86.)],
                        vec![(240., 12.), (240., 86.)],
                    ];
                    for points in &grid {
                        let mut path = PathBuilder::stroke(px(1.));
                        for (i, value) in points.iter().enumerate() {
                            if i == 0 {
                                path.move_to(position(*value));
                            } else {
                                path.line_to(position(*value));
                            }
                        }
                        window.paint_path(
                            path.build().expect("finite overview grid"),
                            p.plot_axis.opacity(0.25),
                        );
                    }
                    for [x, y, w, h] in &graph.areas {
                        window.paint_quad(fill(
                            Bounds::new(
                                position((*x, *y)),
                                size(
                                    bounds.size.width * (*w as f32 / 320.),
                                    bounds.size.height * (*h as f32 / 112.),
                                ),
                            ),
                            area_color,
                        ));
                    }
                    let axes = vec![(36., 12.), (36., 86.), (308., 86.)];
                    for (paths, color, width) in [
                        (std::slice::from_ref(&axes), p.plot_axis, 1.),
                        (graph.references.as_slice(), p.plot_axis, 1.),
                        (graph.paths.as_slice(), curve_color, 2.),
                    ] {
                        for points in paths {
                            let mut path = PathBuilder::stroke(px(width));
                            for (i, value) in points.iter().enumerate() {
                                if i == 0 {
                                    path.move_to(position(*value));
                                } else {
                                    path.line_to(position(*value));
                                }
                            }
                            window.paint_path(path.build().expect("finite overview path"), color);
                        }
                    }
                    for marker in &graph.markers {
                        let mut path = PathBuilder::fill();
                        for i in 0..=16 {
                            let angle = i as f64 * std::f64::consts::TAU / 16.;
                            let point = position((
                                marker.0 + 3. * angle.cos(),
                                marker.1 + 3. * angle.sin(),
                            ));
                            if i == 0 {
                                path.move_to(point);
                            } else {
                                path.line_to(point);
                            }
                        }
                        path.close();
                        window
                            .paint_path(path.build().expect("finite overview marker"), curve_color);
                    }
                },
            )
            .w_full()
            .h(px(132.))
            .rounded_sm()
            .border_1()
            .border_color(p.border)
            .bg(p.surface),
        )
        .child(div().text_size(px(11.)).child(graph.x_label))
}
