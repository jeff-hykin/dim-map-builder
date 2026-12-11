// theme-test.html: Desktop shows an app in a frame (its window), and the page looks different unframed (it adds its own
// title), so the top-level page is just a frame of itself (?framed skips that); inside it, page.tsx is the app over
// sample data.
if (window === top && !new URLSearchParams(location.search).has("framed")) {
    const frame = document.createElement("iframe")
    const url = new URL(location.href)
    url.searchParams.set("framed", "1")
    frame.src = url.href
    frame.title = "Map Editor"
    frame.style.cssText = "position: fixed; inset: 0; width: 100%; height: 100%; border: 0; display: block"
    document.body.appendChild(frame)
} else {
    import("./page.tsx")
}
