package main

import (
	"fmt"
	"log"
	"net/http"
	"os"
	"strconv"
	"strings"
	"time"

	"github.com/gin-gonic/gin"

	exportpb "github.com/kirin2461/Nemaxks/backend/proto/export"
)

// Export Chat (Download CSV/JSON)
func exportChatDownloadHandler(c *gin.Context) {
	handleExport(c, false)
}

// Export Chat (To Server Storage)
func exportChatStorageHandler(c *gin.Context) {
	handleExport(c, true)
}

// streamChunks передаёт каждый чанк в write. first — уже прочитанный первый чанк.
// Возвращает итоговое число сообщений, которое сервис прислал в последнем чанке.
func streamChunks(es *exportStream, first *exportpb.ExportChunk, write func([]byte) error) (int64, error) {
	var total int64
	chunk := first
	for chunk != nil {
		if err := write(chunk.Data); err != nil {
			return total, err
		}
		total = chunk.MessageCount
		next, err := es.next()
		if isStreamEnd(err) {
			break
		}
		if err != nil {
			return total, err
		}
		chunk = next
	}
	return total, nil
}

func handleExport(c *gin.Context, toStorage bool) {
	// 1. Auth
	userIDRaw, _ := c.Get("user_id")
	userID, _ := extractUserID(userIDRaw)

	channelIDStr := c.Query("channel_id")
	format := strings.ToLower(c.DefaultQuery("format", "json"))
	if format != "json" && format != "csv" {
		c.JSON(http.StatusBadRequest, gin.H{"error": "invalid format"})
		return
	}
	// Расширение берётся из проверенного значения, а не из пользовательского ввода.
	ext := format

	if channelIDStr == "" {
		c.JSON(http.StatusBadRequest, gin.H{"error": "channel_id required"})
		return
	}

	cid, err := strconv.ParseUint(channelIDStr, 10, 32)
	if err != nil {
		c.JSON(http.StatusBadRequest, gin.H{"error": "Invalid channel ID"})
		return
	}
	var channel Channel
	if err := db.First(&channel, cid).Error; err != nil {
		c.JSON(http.StatusNotFound, gin.H{"error": "Channel not found"})
		return
	}

	// 2. Permission: ManageMessages or Global Admin
	allowed := false
	if hasGlobalRole(userID, "admin") {
		allowed = true
	} else {
		perms, _ := calculateGuildPermissions(userID, channel.GuildID)
		if (perms&PermManageMessages) != 0 || (perms&PermAdministrator) != 0 {
			allowed = true
		}
	}
	if !allowed {
		c.JSON(http.StatusForbidden, gin.H{"error": "Insufficient permissions to export"})
		return
	}

	// 3. Данные и форматирование — в data-service (поток чанков).
	// Первый чанк читается до отправки заголовков: при сбое клиент получит JSON-ошибку.
	es, err := openExportStream(c.Request.Context(), uint(cid), format)
	if err != nil {
		c.JSON(http.StatusServiceUnavailable, gin.H{"error": "export service unavailable"})
		return
	}
	defer es.Close()

	first, err := es.next()
	if err != nil && !isStreamEnd(err) {
		log.Printf("[export] stream failed before first chunk: %v", err)
		c.JSON(http.StatusServiceUnavailable, gin.H{"error": "export failed"})
		return
	}

	// 4. Process Export
	if toStorage {
		filename := fmt.Sprintf("export_%d_%d.%s", cid, time.Now().Unix(), ext)
		filepath := "./uploads/exports/" + filename
		os.MkdirAll("./uploads/exports", 0750)

		file, err := os.Create(filepath)
		if err != nil {
			c.JSON(http.StatusInternalServerError, gin.H{"error": "Failed to create export file"})
			return
		}
		total, err := streamChunks(es, first, func(b []byte) error {
			_, werr := file.Write(b)
			return werr
		})
		closeErr := file.Close()
		if err == nil {
			err = closeErr
		}
		if err != nil {
			os.Remove(filepath)
			log.Printf("[export] storage export failed: %v", err)
			c.JSON(http.StatusInternalServerError, gin.H{"error": "Export failed"})
			return
		}

		LogAuditViaGRPC(userID, "chat_export_storage", "channel", channelIDStr,
			fmt.Sprintf("format:%s file:%s", format, filename), "", c.ClientIP(), c.Request.UserAgent())

		c.JSON(http.StatusOK, gin.H{"url": "/uploads/exports/" + filename, "count": total})
		return
	}

	// Download: заголовки ставим только после успешного первого чанка.
	if format == "csv" {
		c.Header("Content-Disposition", "attachment; filename=chat_export.csv")
		c.Header("Content-Type", "text/csv; charset=utf-8")
	} else {
		c.Header("Content-Disposition", "attachment; filename=chat_export.json")
		c.Header("Content-Type", "application/json; charset=utf-8")
	}
	c.Status(http.StatusOK)

	total, err := streamChunks(es, first, func(b []byte) error {
		_, werr := c.Writer.Write(b)
		return werr
	})
	if err != nil {
		// Заголовки уже отправлены: ошибку можно только залогировать.
		log.Printf("[export] download stream aborted: %v", err)
	}
	c.Writer.Flush()

	LogAuditViaGRPC(userID, "chat_export_download", "channel", channelIDStr,
		fmt.Sprintf("format:%s count:%d", format, total), "", c.ClientIP(), c.Request.UserAgent())
}
