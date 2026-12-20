package putiosync

import (
	"errors"
	"fmt"
	"net/http"
	"net/netip"
	"os"
	"time"
)

type fixtureTransport struct {
	transport http.Transport
}

func (t *fixtureTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	addr, err := netip.ParseAddrPort(os.Getenv("FIXTURE_ENDPOINT"))
	if err != nil || !addr.Addr().IsLoopback() || req.URL.Host != "api.put.io" || req.Method != http.MethodGet {
		return nil, errors.New("unexpected fixture target")
	}
	local := req.Clone(req.Context())
	local.URL.Scheme = "http"
	local.URL.Host = addr.String()
	local.Host = addr.String()
	return t.transport.RoundTrip(local)
}

func newFixtureClient() *http.Client {
	if os.Getenv("FIXTURE_PROBE") == "1" {
		fmt.Fprintln(os.Stderr, "loopback-only")
	}
	return &http.Client{Transport: &fixtureTransport{}, Timeout: 3 * time.Second}
}

var httpClient = newFixtureClient()
