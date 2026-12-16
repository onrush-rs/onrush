#!/usr/bin/env python3
"""Real-browser acceptance for a generated production app with `rush gen auth`.

Run against a disposable generated application. Test instrumentation adds htmx
attributes to an existing form; application source/assets are never modified.
Requires Python Playwright and its Chromium browser installed.
"""
import argparse
import json
from pathlib import Path
import time
from urllib.parse import urlparse

from playwright.sync_api import sync_playwright, expect


def verify(base_url: str, screenshot: str | None = None) -> dict:
    base_url = base_url.rstrip("/")
    results = {"base_url": base_url, "checks": []}
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(headless=True, args=["--no-sandbox"])
        context = browser.new_context()
        page = context.new_page()
        page.set_default_timeout(15000)
        try:
            # Normal browser form submission must surface server validation as422.
            page.goto(base_url + "/register", wait_until="networkidle")
            form = page.locator('form[action="/register"]')
            form.evaluate("form => { form.noValidate = true; }")
            submitted_email = "browser-preserved@example.test"
            form.locator('[name="email"]').fill(submitted_email)
            form.locator('[name="password"]').fill("short")
            with page.expect_response(
                lambda response: response.url == base_url + "/register"
                and response.request.method == "POST"
            ) as pending:
                form.locator('button[type="submit"]').click()
            response = pending.value
            assert response.status == 422, f"normal validation returned {response.status}"
            expect(page.locator('form[action="/register"] [name="email"]')).to_have_value(submitted_email)
            expect(page.locator('form[action="/register"] [name="password"]')).to_have_value("")
            expect(page.get_by_text("must be at least 12 characters", exact=False)).to_be_visible()
            results["checks"].append({"name": "normal_registration_validation", "status": 422,
                                      "email_preserved": True, "password_redacted": True})

            # Exercise the actual bundled runtime, with no responseHandling override.
            page.goto(base_url + "/register", wait_until="networkidle")
            page.wait_for_function("() => window.htmx && typeof htmx.process === 'function'")
            version = page.evaluate("htmx.version")
            assert str(version).startswith("4."), f"expected bundled htmx4, got {version}"
            navigation_nonce = str(time.time_ns())
            page.evaluate("""nonce => {
                window.__remediationNavigationSentinel = nonce;
                const form = document.querySelector('form[action="/register"]');
                form.noValidate = true;
                form.id = 'remediation-registration-form';
                form.dataset.remediationOriginal = 'true';
                form.setAttribute('hx-post', '/register');
                form.setAttribute('hx-target', '#remediation-registration-form');
                form.setAttribute('hx-select', 'form[action="/register"]');
                form.setAttribute('hx-swap', 'outerHTML');
                htmx.process(form);
            }""", navigation_nonce)
            form = page.locator('#remediation-registration-form')
            htmx_email = "htmx-preserved@example.test"
            form.locator('[name="email"]').fill(htmx_email)
            form.locator('[name="password"]').fill("short")
            with page.expect_response(
                lambda response: response.url == base_url + "/register"
                and response.request.method == "POST"
            ) as pending:
                form.locator('button[type="submit"]').click()
            response = pending.value
            assert response.status == 422, f"htmx validation returned {response.status}"
            request_headers = response.request.all_headers()
            assert request_headers.get("hx-request") == "true", "submission did not use htmx"
            # Original element disappears only after an actual DOM swap.
            expect(page.locator('[data-remediation-original="true"]')).to_have_count(0)
            assert page.evaluate("window.__remediationNavigationSentinel") == navigation_nonce, "htmx submission navigated the document"
            expect(page.locator('form[action="/register"] [name="email"]')).to_have_value(htmx_email)
            expect(page.locator('form[action="/register"] [name="password"]')).to_have_value("")
            expect(page.get_by_text("must be at least 12 characters", exact=False)).to_be_visible()
            results["checks"].append({"name": "htmx_422_swap", "status": 422,
                                      "htmx_version": version, "actual_ajax_request": True,
                                      "document_unchanged": True, "email_preserved": True})
            if screenshot:
                page.screenshot(path=screenshot, full_page=True)

            # Fresh production cookie plus live websocket grant/mount/event roundtrip.
            websockets = []
            page.on("websocket", lambda socket: websockets.append(socket.url))
            page.goto(base_url + "/", wait_until="networkidle")
            counter = page.locator('[data-rush-live="counter"]')
            expect(counter.locator("strong")).to_have_text("0")
            # Playwright URL filtering excludes Secure cookies on HTTP even
            # when Chromium permits/sends them on trustworthy loopback origins.
            cookies = [cookie for cookie in context.cookies()
                       if cookie["domain"].lstrip(".") == urlparse(base_url).hostname]
            production_cookie = next((cookie for cookie in cookies if cookie["name"] == "__Host-_rush_session"), None)
            assert production_cookie is not None, "production signed-session cookie is absent"
            assert production_cookie["secure"] and production_cookie["httpOnly"], "production cookie flags incorrect"
            counter.locator('[rush-click="inc"]').click()
            expect(counter.locator("strong")).to_have_text("1")
            counter.locator('[rush-click="dec"]').click()
            expect(counter.locator("strong")).to_have_text("0")
            assert websockets, "live view did not open a websocket"
            results["checks"].append({"name": "production_live_counter", "cookie_name": production_cookie["name"],
                                      "secure": True, "http_only": True, "sequence": [0, 1, 0],
                                      "websocket_connected": True})
            results["passed"] = True
            return results
        finally:
            context.close()
            browser.close()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default="http://127.0.0.1:32769")
    parser.add_argument("--output", help="write the JSON acceptance result")
    parser.add_argument("--screenshot", help="save the htmx validation result as PNG")
    args = parser.parse_args()
    result = verify(args.base_url, args.screenshot)
    rendered = json.dumps(result, indent=2)
    if args.output:
        Path(args.output).write_text(rendered + "\n")
    print(rendered)


if __name__ == "__main__":
    main()
