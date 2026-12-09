package main

import "time"

// activeBan возвращает действующий бан пользователя или nil.
// Бан действует, пока есть запись в таблице bans и срок не истёк (ExpiresAt == nil — бессрочно).
// Проверяется при логине, обновлении токена и в каждом аутентифицированном запросе.
func activeBan(userID uint) *Ban {
	var bans []Ban
	db.Where("user_id = ? AND (expires_at IS NULL OR expires_at > ?)", userID, time.Now()).
		Limit(1).Find(&bans)
	if len(bans) == 0 {
		return nil
	}
	return &bans[0]
}
