"""Minimal eBay Browse API client (stdlib only).

Needs EBAY_CLIENT_ID and EBAY_CLIENT_SECRET (production keyset). Uses an
application token (client credentials), so no user login.
"""
import base64
import json
import os
import time
import urllib.error
import urllib.parse
import urllib.request

API = "https://api.ebay.com"
GPU_CATEGORY = "27386"  # Computers/Tablets > Components > Graphics/Video Cards
PAGE = 200  # Browse max per page


class Browse:
    def __init__(self, client_id=None, client_secret=None, marketplace="EBAY_US"):
        self.cid = client_id or os.environ["EBAY_CLIENT_ID"]
        self.secret = client_secret or os.environ["EBAY_CLIENT_SECRET"]
        self.marketplace = marketplace
        self._token = None
        self._token_exp = 0.0
        self.calls = 0  # every HTTP call counts against the daily quota

    def token(self) -> str:
        if self._token and time.time() < self._token_exp - 60:
            return self._token
        auth = base64.b64encode(f"{self.cid}:{self.secret}".encode()).decode()
        body = urllib.parse.urlencode({
            "grant_type": "client_credentials",
            "scope": "https://api.ebay.com/oauth/api_scope",
        }).encode()
        req = urllib.request.Request(
            f"{API}/identity/v1/oauth2/token", data=body,
            headers={"Authorization": f"Basic {auth}",
                     "Content-Type": "application/x-www-form-urlencoded"})
        with urllib.request.urlopen(req, timeout=30) as r:
            d = json.load(r)
        self._token = d["access_token"]
        self._token_exp = time.time() + int(d.get("expires_in", 7200))
        return self._token

    def _get(self, path: str, params: dict) -> dict:
        url = f"{API}{path}?{urllib.parse.urlencode(params)}"
        for attempt in range(4):
            req = urllib.request.Request(url, headers={
                "Authorization": f"Bearer {self.token()}",
                "X-EBAY-C-MARKETPLACE-ID": self.marketplace,
            })
            self.calls += 1
            try:
                with urllib.request.urlopen(req, timeout=30) as r:
                    return json.load(r)
            except urllib.error.HTTPError as e:
                if e.code == 429 or e.code >= 500:
                    time.sleep(5 * 2 ** attempt)
                    continue
                if e.code == 401:
                    self._token = None
                    continue
                raise
        raise RuntimeError(f"giving up on {url}")

    def search(self, q: str, max_pages: int = 3):
        """Yield fixed-price item summaries for q in the GPU category.

        Yields (item, complete) where complete is False if we stopped at
        max_pages before reaching the end of the results.
        """
        offset = 0
        for _ in range(max_pages):
            d = self._get("/buy/browse/v1/item_summary/search", {
                "q": q,
                "category_ids": GPU_CATEGORY,
                "filter": "buyingOptions:{FIXED_PRICE},itemLocationCountry:US",
                "limit": PAGE,
                "offset": offset,
            })
            items = d.get("itemSummaries", [])
            for it in items:
                yield it
            offset += PAGE
            if offset >= int(d.get("total", 0)) or not items:
                return
        self.truncated = True
