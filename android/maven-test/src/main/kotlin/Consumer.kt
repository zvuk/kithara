package com.kithara.maven.test

import com.kithara.KitharaPlayer
import com.kithara.PlayerState
import kotlinx.coroutines.flow.StateFlow

fun observe(player: KitharaPlayer): StateFlow<PlayerState> = player.state
