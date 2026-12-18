use http-nu/html *

# Inline artwork keeps the gallery usable without a CDN or an icon service.
export def icon [name: string] {
    let path = match $name {
        stack => "M2 7 12 2l10 5-10 5L2 7Zm0 5 10 5 10-5M2 17l10 5 10-5"
        search => "M18 10.5a7.5 7.5 0 1 1-15 0 7.5 7.5 0 0 1 15 0Zm-2.2 5.3L21 21"
        folder => "M3 6a2 2 0 0 1 2-2h5l2 3h7a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2ZM3 10h18"
        story => "M6 4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v17l-6-4-6 4Z"
        right => "m9 6 6 6-6 6"
        left => "m15 6-6 6 6 6"
        link => "M10 13a5 5 0 0 0 7 0l3-3a5 5 0 0 0-7-7l-2 2m3 6a5 5 0 0 0-7 0l-3 3a5 5 0 0 0 7 7l2-2"
        copy => "M10 9h9a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-9a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2ZM5 15H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"
        terminal => "m5 5 7 7-7 7m8 0h6"
        preview => "M3 4h18v16H3zM3 9h18M9 9v11"
        spec => "m7 7-5 5 5 5m10-10 5 5-5 5M14 4l-4 16"
        file => "M6 2h8l5 5v15H5V2ZM14 2v6h5M9 12h6m-6 4h5"
        desktop => "M2 4h20v13H2zM12 17v4M8 21h8"
        mobile => "M7 2h10v20H7zM11 18h2"
        reset => "M3 5v6h6M3 11a9 9 0 1 1 2.4 7"
        panel => "M2 4h20v16H2zM9 4v16"
        check => "m4 12 5 5L20 6"
        alert => "M12 8v5m0 3v.1M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0Z"
    }
    SVG {class: $"icon i-($name)", viewBox: "0 0 24 24", fill: none, stroke: currentColor,
        stroke-width: "1.8", stroke-linecap: round, stroke-linejoin: round, aria-hidden: "true"} (PATH {d: $path})
}
