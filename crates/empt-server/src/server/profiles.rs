use super::*;
use usage::Period;

pub(super) const DAY: i64 = 86_400;
pub(super) fn pst_day(at: i64) -> i64 {
    (at - 8 * 3600).div_euclid(DAY) * DAY + 8 * 3600
}

#[derive(Deserialize)]
pub(super) struct ProfileRequest {
    member: String,
    period: Option<Period>,
}

#[derive(Deserialize)]
pub(super) struct Visibility {
    visible: bool,
}

pub(super) fn record_joined(db: &Connection, member: &str, at: i64) -> Result<()> {
    db.execute(
        "INSERT INTO member_joined VALUES (?,?) ON CONFLICT DO NOTHING",
        params![member, at],
    )?;
    Ok(())
}

impl Workspace {
    pub(super) fn heartbeat(&self, who: &Identity) -> Result<Value> {
        let at = now();
        self.db.execute(
            "INSERT INTO member_days VALUES (?,?,?) ON CONFLICT DO NOTHING",
            params![who.member, pst_day(at), at],
        )?;
        Ok(json!({"ok":true}))
    }

    fn profile_policy(&self) -> Result<(Option<i64>, bool)> {
        Ok(self
            .db
            .query_row(
                "SELECT created_at,profiles_visible FROM workspace_profile WHERE slot=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((None, false)))
    }

    pub(super) fn set_profile_visibility(
        &mut self,
        who: &Identity,
        settings: Visibility,
    ) -> Result<Value> {
        if !who.role.can_manage() {
            return Err(forbidden());
        }
        let tx = self.db.transaction()?;
        let changed = tx.execute(
            "INSERT INTO workspace_profile(slot,profiles_visible) VALUES (1,?)
             ON CONFLICT(slot) DO UPDATE SET profiles_visible=excluded.profiles_visible
             WHERE workspace_profile.profiles_visible IS NOT excluded.profiles_visible",
            [settings.visible],
        )?;
        if changed != 0 {
            audit::record(
                &tx,
                who,
                None,
                "profile_visibility",
                json!({"visible":settings.visible}),
            )?;
        }
        tx.commit()?;
        Ok(json!({"visible":settings.visible}))
    }

    pub(super) fn profiles(&self, who: &Identity) -> Result<Value> {
        let (created, publicly_visible) = self.profile_policy()?;
        let end = now() + 1;
        let day = pst_day(end - 1);
        let mut query = self.db.prepare(
            "WITH periods(label,start) AS (VALUES ('1d',?1),('7d',?2),('30d',?3))
             SELECT m.id,COALESCE(e.nickname,m.name),m.role,j.joined_at,d.online_at,
                    p.label,COUNT(u.id),SUM(u.input_tokens),SUM(u.output_tokens),SUM(u.estimate_nanos)
             FROM members m CROSS JOIN periods p
             LEFT JOIN enrollment e ON e.member=m.id
             LEFT JOIN member_joined j ON j.member=m.id
             LEFT JOIN member_days d ON d.member=m.id AND d.day=?4
             LEFT JOIN usage u ON u.member=m.id AND u.finished_at>=p.start AND u.finished_at<?5
             WHERE m.enabled=1 AND (m.id=?6 OR (?7 AND m.role!='vps_admin'))
             GROUP BY m.id,p.label ORDER BY m.name,m.id",
        )?;
        let mut result = query.query(params![
            Period::Day.start(end),
            Period::Week.start(end),
            Period::Month.start(end),
            day,
            end,
            who.member,
            publicly_visible || who.role.can_manage()
        ])?;
        let mut rows: Vec<Value> = Vec::new();
        while let Some(row) = result.next()? {
            let id: String = row.get(0)?;
            if rows.last().is_none_or(|last| last["member"] != id) {
                rows.push(json!({"member":id,"name":row.get::<_,String>(1)?,"role":row.get::<_,String>(2)?,
                    "joined_at":row.get::<_,Option<i64>>(3)?,"online_at":row.get::<_,Option<i64>>(4)?,
                    "usage":{}}));
            }
            let period: String = row.get(5)?;
            rows.last_mut().unwrap()["usage"][period] = json!({
                "requests":row.get::<_,i64>(6)?, "input_tokens":row.get::<_,Option<i64>>(7)?,
                "output_tokens":row.get::<_,Option<i64>>(8)?, "estimated_usd_nanos":row.get::<_,Option<i64>>(9)?
            });
        }
        Ok(
            json!({"created_at":created,"profiles_visible":publicly_visible,
            "can_manage":who.role.can_manage(),"day":day,"members":rows}),
        )
    }

    pub(super) fn profile(&self, who: &Identity, request: ProfileRequest) -> Result<Value> {
        let (created, publicly_visible) = self.profile_policy()?;
        if who.member != request.member && !who.role.can_manage() && !publicly_visible {
            return Err(forbidden());
        }
        let (name, joined): (String, Option<i64>) = self
            .db
            .query_row(
                "SELECT COALESCE(e.nickname,m.name),j.joined_at FROM members m
             LEFT JOIN enrollment e ON e.member=m.id LEFT JOIN member_joined j ON j.member=m.id
             WHERE m.id=? AND m.enabled=1 AND (m.role!='vps_admin' OR m.id=?)",
                params![request.member, who.member],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(missing)?;
        let lifetime = self.db.query_row(
            "SELECT SUM(input_tokens),SUM(output_tokens),SUM(estimate_nanos),SUM(actual_nanos),
                    COUNT(CASE WHEN estimate_nanos IS NULL AND actual_nanos IS NULL THEN 1 END),
                    SUM(COALESCE(actual_nanos,estimate_nanos))
             FROM usage WHERE member=?", [&request.member], |row| {
                Ok(json!({"input_tokens":row.get::<_,Option<i64>>(0)?,"output_tokens":row.get::<_,Option<i64>>(1)?,
                    "estimated_usd_nanos":row.get::<_,Option<i64>>(2)?,"actual_usd_nanos":row.get::<_,Option<i64>>(3)?,
                    "unknown_cost_requests":row.get::<_,i64>(4)?,"spend_nanos":row.get::<_,Option<i64>>(5)?}))
            },
        )?;
        let end = now() + 1;
        let day = pst_day(end - 1);
        let (start, step) = match request.period {
            Some(Period::Day) => (Period::Day.start(end), 3600),
            Some(period @ (Period::Week | Period::Month)) => (period.start(end), DAY),
            Some(_) => return Err(invalid()),
            None => (day - 29 * DAY, DAY),
        };
        let mut query = self.db.prepare(
            "WITH events AS (
                SELECT finished_at AS at,NULL AS online_at,id,input_tokens,output_tokens,estimate_nanos
                FROM usage WHERE member=?1 AND finished_at>=?2 AND finished_at<?3
                UNION ALL
                SELECT online_at,online_at,NULL,NULL,NULL,NULL
                FROM member_days WHERE member=?1 AND online_at>=?2 AND online_at<?3
             )
             SELECT ?2 + (at-?2)/?4*?4 AS bucket,MIN(online_at),SUM(input_tokens),
                    SUM(output_tokens),COUNT(id),SUM(estimate_nanos)
             FROM events GROUP BY bucket ORDER BY bucket DESC",
        )?;
        let activity = query.query_map(params![request.member,start,end,step], |row| {
            Ok(json!({"day":row.get::<_,i64>(0)?,"online_at":row.get::<_,Option<i64>>(1)?,
                "input_tokens":row.get::<_,Option<i64>>(2)?,"output_tokens":row.get::<_,Option<i64>>(3)?,
                "requests":row.get::<_,i64>(4)?,"estimated_usd_nanos":row.get::<_,Option<i64>>(5)?}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(
            json!({"member":request.member,"name":name,"joined_at":joined,"created_at":created,
            "lifetime":lifetime,"activity":activity,"day":day,"start":start,"end":end,"step":step}),
        )
    }
}
