package main

import (
	"encoding/json"
	"fmt"
	"os"
	"time"

	"go.etcd.io/bbolt"
)

func main() {
	db, err := bbolt.Open(os.Args[1], 0600, &bbolt.Options{ReadOnly: true, Timeout: time.Second})
	if err != nil {
		os.Exit(1)
	}
	defer db.Close()
	err = db.View(func(tx *bbolt.Tx) error {
		var row struct {
			Status   string
			RemoteID int64
			Size     int64
			CRC32    string
		}
		files := tx.Bucket([]byte("files"))
		if files == nil {
			return fmt.Errorf("missing files bucket")
		}
		if err := json.Unmarshal(files.Get([]byte(os.Args[2])), &row); err != nil {
			return err
		}
		fmt.Printf("%s %d %d %s\n", row.Status, row.RemoteID, row.Size, row.CRC32)
		return nil
	})
	if err != nil {
		os.Exit(1)
	}
}
