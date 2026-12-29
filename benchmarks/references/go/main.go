package main

import (
	"bufio"
	"fmt"
	"io"
	"net"
	"os"
	"runtime"
	"slices"
	"strconv"
	"sync"
	"time"
)

func stepWork(seed int64, lane int64) int64 {
	x := ((seed * 6364136223846793005) + 1442695040888963407) ^ (lane * 1013904223)
	return (x & 1048575) + 1
}

func runSpawn(pairs int64) {
	var acc int64
	for i := int64(0); i < pairs; i++ {
		var wg sync.WaitGroup
		var a, b int64
		wg.Add(2)
		go func(idx int64) {
			defer wg.Done()
			a = stepWork(idx, 1)
		}(i)
		go func(idx int64) {
			defer wg.Done()
			b = stepWork(idx, 2)
		}(i)
		wg.Wait()
		acc += a + b
	}
	fmt.Printf("completions=%d peak_slots=2 checksum=%d\n", pairs*2, acc)
}

func pct(sorted []int64, num, den int) int64 {
	if len(sorted) == 0 {
		return 0
	}
	return sorted[((len(sorted)-1)*num)/den]
}

func runChannel(mode string, rounds int64) {
	samples := make([]int64, rounds)
	var acc int64

	switch mode {
	case "cap1", "cap64":
		capVal := 1
		if mode == "cap64" {
			capVal = 64
		}
		req := make(chan int64, capVal)
		resp := make(chan int64, capVal)
		var wg sync.WaitGroup
		var pongAcc int64
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := int64(0); i < rounds; i++ {
				expected := i + 1
				got := <-req
				if got != expected {
					os.Exit(4)
				}
				resp <- got
				pongAcc += got
			}
			close(resp)
		}()
		for i := int64(0); i < rounds; i++ {
			v := i + 1
			t0 := time.Now()
			req <- v
			reply := <-resp
			dt := time.Since(t0).Nanoseconds()
			if reply != v {
				os.Exit(4)
			}
			samples[i] = dt
			acc += reply
		}
		close(req)
		wg.Wait()
		if acc != pongAcc {
			os.Exit(4)
		}
	case "oneshot":
		for i := int64(0); i < rounds; i++ {
			v := i + 1
			ch := make(chan int64, 1)
			var wg sync.WaitGroup
			var got int64
			t0 := time.Now()
			wg.Add(2)
			go func() {
				defer wg.Done()
				ch <- v
				close(ch)
			}()
			go func() {
				defer wg.Done()
				got = <-ch
			}()
			wg.Wait()
			dt := time.Since(t0).Nanoseconds()
			if got != v {
				os.Exit(4)
			}
			samples[i] = dt
			acc += got
		}
	default:
		os.Exit(3)
	}

	slices.Sort(samples)
	fmt.Printf(
		"mode=%s rounds=%d checksum=%d rtt_p50_ns=%d rtt_p95_ns=%d rtt_p99_ns=%d rtt_max_ns=%d\n",
		mode, rounds, acc,
		pct(samples, 50, 100), pct(samples, 95, 100), pct(samples, 99, 100), samples[len(samples)-1],
	)
}

func handleHTTPConn(conn net.Conn, timeout time.Duration) bool {
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(timeout))
	reader := bufio.NewReader(conn)
	for {
		line, err := reader.ReadString('\n')
		if err != nil {
			return false
		}
		if line == "\r\n" || line == "\n" {
			break
		}
	}
	const resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 15\r\nConnection: close\r\n\r\ntrout-bench-ok\n"
	_, err := io.WriteString(conn, resp)
	return err == nil
}

func runHTTP(maxConns int, readTimeoutMs int, concurrency int) {
	if concurrency < 1 {
		concurrency = 1
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		os.Exit(1)
	}
	defer ln.Close()
	fmt.Println(ln.Addr().String())
	_ = os.Stdout.Sync()

	timeout := time.Duration(readTimeoutMs) * time.Millisecond
	sem := make(chan struct{}, concurrency)
	var wg sync.WaitGroup
	var mu sync.Mutex
	served := 0
	errors := 0

	for i := 0; i < maxConns; i++ {
		sem <- struct{}{}
		conn, err := ln.Accept()
		if err != nil {
			<-sem
			mu.Lock()
			errors++
			mu.Unlock()
			continue
		}
		wg.Add(1)
		go func(c net.Conn) {
			defer wg.Done()
			defer func() { <-sem }()
			ok := handleHTTPConn(c, timeout)
			mu.Lock()
			if ok {
				served++
			} else {
				errors++
			}
			mu.Unlock()
		}(conn)
	}
	wg.Wait()
	fmt.Printf("served=%d errors=%d\n", served, errors)
}

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: ref <spawn|channel|http> ...")
		os.Exit(2)
	}
	if env := os.Getenv("TROUT_REF_WORKERS"); env != "" {
		if w, err := strconv.Atoi(env); err == nil && w > 0 {
			runtime.GOMAXPROCS(w)
		}
	}
	switch os.Args[1] {
	case "spawn":
		pairs := int64(50000)
		if len(os.Args) > 2 {
			if v, err := strconv.ParseInt(os.Args[2], 10, 64); err == nil && v > 0 {
				pairs = v
			}
		}
		runSpawn(pairs)
	case "channel":
		mode := "cap1"
		rounds := int64(2000)
		if len(os.Args) > 2 {
			mode = os.Args[2]
		}
		if len(os.Args) > 3 {
			if v, err := strconv.ParseInt(os.Args[3], 10, 64); err == nil && v > 0 {
				rounds = v
			}
		}
		runChannel(mode, rounds)
	case "http":
		maxConns := 32
		timeoutMs := 500
		concurrency := 1
		if len(os.Args) > 2 {
			if v, err := strconv.Atoi(os.Args[2]); err == nil && v > 0 {
				maxConns = v
			}
		}
		if len(os.Args) > 3 {
			if v, err := strconv.Atoi(os.Args[3]); err == nil && v > 0 {
				timeoutMs = v
			}
		}
		if len(os.Args) > 4 {
			if v, err := strconv.Atoi(os.Args[4]); err == nil && v > 0 {
				concurrency = v
			}
		}
		runHTTP(maxConns, timeoutMs, concurrency)
	default:
		os.Exit(2)
	}
}
